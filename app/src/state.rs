//! Application state shared by every view: the store, scan locations, which
//! scans are selected, the running scan, and transient notices.
//!
//! Views hold an `Entity<AppState>`, read it in `render`, and call its methods
//! to change it; every change ends in `cx.notify()` so observers re-render.

use crate::schedule::{self, BackendStatus, ExternalScan};
use crate::settings::{LocationSchedule, RetentionSettings, ScanNotify, ScheduleStatus, Settings};
use diskdiff_engine::{Progress, PruneOutcome, PrunePlan, RetentionPolicy, ScanInfo, ScanOptions, Store, adb, query};
use gpui_kit::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Size,
    /// By |delta|.
    Delta,
    /// Growers first, then shrinkers, each by |delta|.
    DeltaSigned,
    Name,
}

impl SortKey {
    pub const ALL: [SortKey; 4] = [SortKey::Size, SortKey::Delta, SortKey::DeltaSigned, SortKey::Name];
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Size => "Size",
            SortKey::Delta => "Change",
            SortKey::DeltaSigned => "Change +/−",
            SortKey::Name => "Name",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsightsTab {
    Suggestions,
    Largest,
    Changes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Files,
    Insights(InsightsTab),
}

/// Time window displayed on the scan graph.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GraphRange {
    Days30,
    Days90,
    Year1,
    #[default]
    All,
}

impl GraphRange {
    pub const ALL: [GraphRange; 4] = [GraphRange::Days30, GraphRange::Days90, GraphRange::Year1, GraphRange::All];

    pub fn seconds(self) -> Option<i64> {
        const DAY: i64 = 86_400;
        match self {
            GraphRange::Days30 => Some(30 * DAY),
            GraphRange::Days90 => Some(90 * DAY),
            GraphRange::Year1 => Some(365 * DAY),
            GraphRange::All => None,
        }
    }
}

pub struct ScanJob {
    /// Identifies the scan to agents asking for its status (see `control`).
    pub id: u64,
    pub root: PathBuf,
    pub progress: Arc<Progress>,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub title: SharedString,
    pub detail: Option<SharedString>,
    /// A path under the detail: one line shortened from the start, or in
    /// full (wrapped at its separators) once clicked.
    pub path: Option<SharedString>,
    /// The path is shown in full; the toast then stays until dismissed.
    pub expanded: bool,
    pub id: u64,
}

pub struct AppState {
    pub store: Arc<Store>,
    pub settings: Settings,
    /// Every scan in the store, oldest first.
    pub scans: Vec<ScanInfo>,
    /// The location whose history is shown.
    pub location: Option<PathBuf>,
    pub current: Option<i64>,
    pub compare: Option<i64>,
    pub job: Option<ScanJob>,
    /// Live state of an out-of-process scheduled scan, if one was already
    /// running when the user opened DiskDiff.
    pub external_scan: Option<ExternalScan>,
    pub sort: SortKey,
    pub descending: bool,
    pub graph_range: GraphRange,
    pub screen: Screen,
    pub toast: Option<Toast>,
    /// A request for the browser to reveal a path; the counter makes repeated
    /// requests for the same path distinct.
    pub reveal: Option<(PathBuf, u64)>,
    /// Bumped whenever stored data changes, so views drop cached listings.
    pub data_version: u64,
    pub banner: Option<SharedString>,
    pub show_manage: bool,
    pub show_schedules: bool,
    pub schedule_status: ScheduleStatus,
    pub scheduler_backend: BackendStatus,
    /// Full Disk Access as last checked; `None` until the first check.
    pub full_access: Option<bool>,
    pub access_prompt_dismissed: bool,
    /// Connected Android devices discovered via ADB.
    pub adb_devices: Vec<adb::Device>,
    /// Whether `adb` is installed; `None` until the first check completes.
    pub adb_available: Option<bool>,
    /// True while a background `adb devices` refresh is in flight.
    adb_refreshing: bool,
    /// The running and last finished scan as agents see them; read off the
    /// main thread by the control server.
    pub jobs: crate::control::Jobs,
    last_signature: Option<(u64, i64, u64)>,
    counter: u64,
    next_job: u64,
}

impl AppState {
    pub fn new(store: Arc<Store>, cx: &mut Context<Self>) -> Self {
        let settings = Settings::load();
        let schedule_status = ScheduleStatus::load();
        let scheduler_backend = schedule::query_os_scheduler(&settings);
        let mut s = AppState {
            store,
            location: None,
            settings,
            scans: Vec::new(),
            current: None,
            compare: None,
            job: None,
            external_scan: schedule::read_external_scan(),
            sort: SortKey::Size,
            descending: true,
            graph_range: GraphRange::All,
            screen: Screen::Files,
            toast: None,
            reveal: None,
            data_version: 0,
            banner: None,
            show_manage: false,
            show_schedules: false,
            schedule_status,
            scheduler_backend,
            full_access: None,
            access_prompt_dismissed: false,
            adb_devices: Vec::new(),
            adb_available: None,
            adb_refreshing: false,
            jobs: Default::default(),
            last_signature: None,
            counter: 0,
            next_job: 0,
        };
        s.reload_scans();
        // First launch with existing scans: start at the newest scan's folder.
        if s.settings.location.is_none() {
            if let Some(newest) = s.scans.iter().rev().find(|x| !x.temporary) {
                let root = PathBuf::from(&newest.root);
                if !s.settings.locations.contains(&root) {
                    s.settings.locations.push(root.clone());
                }
                s.settings.location = Some(root);
            }
        }
        s.location = s
            .settings
            .location
            .clone()
            .filter(|l| s.settings.locations.contains(l))
            .or_else(|| s.settings.locations.first().cloned());
        s.select_newest();
        s.check_access(cx);
        s.refresh_adb_devices(cx);
        s.seed_favorites();
        s.watch_external_scan(cx);
        if schedule::needs_refresh(&s.settings) {
            s.sync_scheduler(cx);
        }
        s
    }

    /// True when either an in-app scan or a headless scheduled scan is running.
    pub fn is_scanning(&self) -> bool {
        self.job.is_some() || self.external_scan.is_some()
    }

    /// Lightly watches for a headless scheduled scan so opening DiskDiff
    /// mid-scan shows live progress + Cancel and auto-reloads when it finishes.
    fn watch_external_scan(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let fast = this
                    .read_with(cx, |s, _| s.external_scan.is_some())
                    .unwrap_or(false);
                let delay = if fast { Duration::from_millis(500) } else { Duration::from_secs(2) };
                cx.background_executor().timer(delay).await;
                let ext = cx.background_executor().spawn(async { schedule::read_external_scan() }).await;
                let alive = this.update(cx, |s, cx| {
                    let was_active = s.external_scan.is_some();
                    let changed = s.external_scan != ext;
                    s.external_scan = ext;
                    if was_active && s.external_scan.is_none() {
                        s.sync_external_changes(cx);
                    } else if changed {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// First run with the sidebar: start from Finder's usual favorites.
    fn seed_favorites(&mut self) {
        if self.settings.favorites.is_some() {
            return;
        }
        // Finder's defaults on macOS; the user folders the platform knows about elsewhere.
        let home = dirs::home_dir().unwrap_or_default();
        let mut favorites: Vec<PathBuf> =
            [dirs::desktop_dir(), dirs::document_dir(), dirs::download_dir()].into_iter().flatten().collect();
        if cfg!(target_os = "macos") {
            favorites.push(PathBuf::from("/Applications"));
        }
        favorites.push(home);
        self.settings.favorites = Some(favorites);
        self.settings.save();
    }

    pub fn favorites(&self) -> &[PathBuf] {
        self.settings.favorites.as_deref().unwrap_or_default()
    }

    pub fn is_favorite(&self, path: &Path) -> bool {
        self.favorites().iter().any(|f| f == path)
    }

    pub fn toggle_favorite(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let list = self.settings.favorites.get_or_insert_with(Vec::new);
        if let Some(ix) = list.iter().position(|f| *f == path) {
            list.remove(ix);
        } else {
            list.push(path);
        }
        self.settings.save();
        cx.notify();
    }

    /// Moves favorite `from` into the place of favorite `to`.
    pub fn move_favorite(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let Some(list) = self.settings.favorites.as_mut() else { return };
        if from >= list.len() || to >= list.len() || from == to {
            return;
        }
        let item = list.remove(from);
        list.insert(to, item);
        self.settings.save();
        cx.notify();
    }

    /// Sets the sidebar width; `save` writes it to disk (at the end of a drag).
    pub fn set_sidebar_width(&mut self, width: f32, save: bool, cx: &mut Context<Self>) {
        let width = width.clamp(crate::sidebar::MIN_WIDTH, crate::sidebar::MAX_WIDTH);
        if (self.settings.sidebar_width - width).abs() > 0.5 {
            self.settings.sidebar_width = width;
            cx.notify();
        }
        if save {
            self.settings.save();
        }
    }

    pub fn set_sidebar(&mut self, show: bool, cx: &mut Context<Self>) {
        self.settings.show_sidebar = show;
        self.settings.save();
        cx.notify();
    }

    fn reload_scans(&mut self) {
        match self.store.scans() {
            Ok(v) => {
                self.scans = v;
                self.last_signature = self.store.signature().ok();
            }
            Err(e) => self.banner = Some(format!("Could not read the scan history: {e}").into()),
        }
    }

    /// Cheap check for scans written or pruned by another process (CLI or
    /// background scheduler). Called on window activation and IPC Reload.
    pub fn sync_external_changes(&mut self, cx: &mut Context<Self>) {
        self.schedule_status = ScheduleStatus::load();
        if let Ok(sig) = self.store.signature()
            && self.last_signature != Some(sig)
        {
            self.after_store_change(cx);
        } else {
            cx.notify();
        }
    }

    pub fn scan(&self, id: i64) -> Option<&ScanInfo> {
        self.scans.iter().find(|s| s.id == id)
    }

    pub fn current_scan(&self) -> Option<&ScanInfo> {
        self.current.and_then(|id| self.scan(id))
    }

    pub fn compare_scan(&self) -> Option<&ScanInfo> {
        self.compare.and_then(|id| self.scan(id))
    }

    /// Scans of the selected location, oldest first, including a temporary
    /// scan of exactly that folder.
    pub fn history(&self) -> Vec<&ScanInfo> {
        let Some(loc) = &self.location else { return Vec::new() };
        self.scans.iter().filter(|s| Path::new(&s.root) == loc).collect()
    }

    /// The root the browser shows: the current scan's.
    pub fn root(&self) -> Option<PathBuf> {
        self.current_scan().map(|s| PathBuf::from(&s.root))
    }

    /// The running scan, when the browser shows it live: a scan of the shown
    /// location, or any scan while there is nothing else to show.
    pub fn live_job(&self) -> Option<&ScanJob> {
        let job = self.job.as_ref()?;
        let root = self.root();
        (root.is_none() || root.as_ref() == Some(&job.root) || self.location.as_ref() == Some(&job.root)).then_some(job)
    }

    /// Whether the browser shows deltas.
    pub fn comparing(&self) -> bool {
        self.compare_scan().is_some() && self.current_scan().is_some_and(|s| !s.temporary)
    }

    fn select_newest(&mut self) {
        let newest = self.history().last().map(|s| s.id);
        self.current = newest;
        self.compare = self.default_compare();
    }

    /// The saved scan just before the current one, or none.
    fn default_compare(&self) -> Option<i64> {
        let cur = self.current_scan()?;
        if cur.temporary {
            return None;
        }
        let hist = self.history();
        let ix = hist.iter().position(|s| s.id == cur.id)?;
        hist[..ix].iter().rev().find(|s| !s.temporary).map(|s| s.id)
    }

    pub fn set_current(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.current == Some(id) {
            return;
        }
        self.current = Some(id);
        self.compare = self.default_compare();
        cx.notify();
    }

    pub fn set_compare(&mut self, id: Option<i64>, cx: &mut Context<Self>) {
        if self.current_scan().is_some_and(|s| s.temporary) || id == self.current {
            return;
        }
        if self.compare != id {
            self.compare = id;
            cx.notify();
        }
    }

    pub fn set_location(&mut self, loc: PathBuf, cx: &mut Context<Self>) {
        self.track_location(&loc, cx);
        self.settings.location = Some(loc.clone());
        self.settings.save();
        self.location = Some(loc);
        self.select_newest();
        cx.notify();
    }

    fn track_location(&mut self, loc: &Path, cx: &mut Context<Self>) {
        if self.settings.locations.iter().any(|l| l == loc) {
            return;
        }
        self.settings.locations.push(loc.to_path_buf());
        // The first location on a shared schedule is what makes it run.
        if self.settings.same_schedule && self.settings.background_scans_enabled {
            self.settings.save();
            self.sync_scheduler(cx);
        }
    }

    pub fn forget_location(&mut self, loc: &Path, cx: &mut Context<Self>) {
        self.settings.locations.retain(|l| l != loc);
        self.settings.retention.locations.retain(|l| l != loc);
        self.settings.retention.own.remove(loc);
        let removed_schedule = self.settings.schedules.remove(loc).is_some();
        if self.location.as_deref() == Some(loc) {
            self.location = self.settings.locations.first().cloned();
            self.settings.location = self.location.clone();
            self.select_newest();
        }
        self.settings.save();
        if (removed_schedule || self.settings.same_schedule) && self.settings.background_scans_enabled {
            self.sync_scheduler(cx);
        }
        cx.notify();
    }

    pub fn set_graph_range(&mut self, range: GraphRange, cx: &mut Context<Self>) {
        if self.graph_range != range {
            self.graph_range = range;
            cx.notify();
        }
    }

    pub fn set_pinned(&mut self, id: i64, pinned: bool, cx: &mut Context<Self>) {
        match self.store.set_pinned(id, pinned) {
            Ok(()) => {
                if let Some(s) = self.scans.iter_mut().find(|s| s.id == id) {
                    s.pinned = pinned;
                }
                self.last_signature = self.store.signature().ok();
                self.data_version += 1;
                cx.notify();
            }
            Err(e) => self.notify_toast("Couldn’t update pin", Some(e.to_string().into()), cx),
        }
    }

    /// Sets the schedule of one location, or with `None` the one all locations share.
    pub fn set_schedule(&mut self, root: Option<PathBuf>, mut sched: LocationSchedule, cx: &mut Context<Self>) {
        let mut updated = self.settings.clone();
        sched.since = Some(schedule::now_unix());
        match root {
            None => updated.shared_schedule = sched,
            Some(root) if sched.cadence.is_enabled() => {
                updated.schedules.insert(root, sched);
            }
            Some(root) => {
                updated.schedules.remove(&root);
            }
        }
        self.apply_schedule_settings(updated, cx);
    }

    /// Switches between one schedule for all locations and one for each. Each
    /// side keeps its settings for when the user switches back.
    pub fn set_same_schedule(&mut self, same: bool, cx: &mut Context<Self>) {
        let mut updated = self.settings.clone();
        if same && !updated.shared_schedule.cadence.is_enabled() {
            // Start from a schedule the user already picked.
            if let Some(s) = updated.locations.iter().map(|l| updated.schedule_for(l)).find(|s| s.cadence.is_enabled()) {
                updated.shared_schedule = s;
            }
        }
        updated.same_schedule = same;
        updated.start_schedules(schedule::now_unix());
        self.apply_schedule_settings(updated, cx);
    }

    fn apply_schedule_settings(&mut self, updated: Settings, cx: &mut Context<Self>) {
        if self.save_schedule_settings(updated, cx) {
            if self.settings.background_scans_enabled {
                self.sync_scheduler(cx);
            } else {
                self.scheduler_backend = schedule::query_os_scheduler(&self.settings);
            }
        }
        cx.notify();
    }

    pub fn set_background_scans_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut updated = self.settings.clone();
        updated.background_scans_enabled = enabled;
        if enabled {
            updated.start_schedules(schedule::now_unix());
        }
        if self.save_schedule_settings(updated, cx) {
            self.sync_scheduler(cx);
        }
        cx.notify();
    }

    fn save_schedule_settings(&mut self, updated: Settings, cx: &mut Context<Self>) -> bool {
        match updated.try_save() {
            Ok(()) => {
                self.settings = updated;
                true
            }
            Err(e) => {
                self.notify_toast("Couldn’t save background scan settings", Some(format!("{e:#}").into()), cx);
                false
            }
        }
    }

    pub fn set_skip_on_battery(&mut self, skip: bool, cx: &mut Context<Self>) {
        self.settings.skip_on_battery = skip;
        self.settings.save();
        cx.notify();
    }

    pub fn set_show_scan_menubar_icon(&mut self, show: bool, cx: &mut Context<Self>) {
        self.settings.show_scan_menubar_icon = show;
        self.settings.save();
        cx.notify();
    }

    pub fn set_scan_notifications(&mut self, mode: ScanNotify, cx: &mut Context<Self>) {
        self.settings.scan_notifications = mode;
        self.settings.save();
        cx.notify();
    }

    pub fn set_retention(&mut self, retention: RetentionSettings, cx: &mut Context<Self>) {
        let previous = std::mem::replace(&mut self.settings.retention, retention);
        if let Err(e) = self.settings.try_save() {
            self.settings.retention = previous;
            self.notify_toast("Couldn’t save cleanup settings", Some(format!("{e:#}").into()), cx);
        }
        cx.notify();
    }

    pub fn refresh_schedule_status(&mut self, cx: &mut Context<Self>) {
        self.schedule_status = ScheduleStatus::load();
        self.scheduler_backend = schedule::query_os_scheduler(&self.settings);
        cx.notify();
    }

    fn sync_scheduler(&mut self, cx: &mut Context<Self>) {
        match schedule::sync_os_scheduler(&self.settings) {
            Ok(st) => {
                self.scheduler_backend = st;
                self.settings.scheduler_executable = schedule::scheduler_executable().ok();
                self.settings.save();
            }
            Err(e) => {
                self.scheduler_backend = schedule::query_os_scheduler(&self.settings);
                self.scheduler_backend.detail = format!("{e:#}");
                self.notify_toast("Couldn’t update background schedule", Some(format!("{e:#}").into()), cx);
            }
        }
    }

    /// Runs automatic cleanup after a saved scan, or applies a confirmed manual preview.
    pub fn run_retention(
        &mut self,
        confirmed: Option<PrunePlan>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<PruneOutcome>> {
        let store = self.store.clone();
        let policy: RetentionPolicy = (&self.settings.retention).into();
        let manual = confirmed.is_some();
        let now = schedule::now_unix();
        let bg = cx.background_executor().spawn(async move {
            match confirmed {
                Some(plan) => store.prune_confirmed(policy, now, &plan),
                None => store.prune_automatically(now, || (&Settings::load().retention).into()),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = bg.await;
            let _ = this.update(cx, |this, cx| match &result {
                Ok(out) => {
                    if out.deleted_scans > 0 {
                        this.schedule_status.last_pruned_at = Some(now);
                        this.schedule_status.last_pruned_count = out.deleted_scans;
                        this.schedule_status.save();
                        this.after_store_change(cx);
                    }
                }
                Err(e) => {
                    if manual {
                        this.after_store_change(cx);
                    }
                    this.notify_toast("Scan cleanup stopped", Some(format!("{e:#}").into()), cx);
                }
            });
            result
        })
    }

    pub fn set_sort(&mut self, sort: SortKey, cx: &mut Context<Self>) {
        self.sort = sort;
        cx.notify();
    }

    pub fn toggle_order(&mut self, cx: &mut Context<Self>) {
        self.descending = !self.descending;
        cx.notify();
    }

    pub fn set_graph_free(&mut self, free: bool, cx: &mut Context<Self>) {
        self.settings.graph_free = free;
        self.settings.save();
        cx.notify();
    }

    pub fn set_deep_activity(&mut self, on: bool, cx: &mut Context<Self>) {
        self.settings.deep_activity = on;
        self.settings.save();
        cx.notify();
    }

    pub fn set_screen(&mut self, screen: Screen, cx: &mut Context<Self>) {
        self.screen = screen;
        cx.notify();
    }

    /// Switches to the file list and asks the browser to reveal `path`.
    pub fn go_to(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.counter += 1;
        self.reveal = Some((path, self.counter));
        self.screen = Screen::Files;
        cx.notify();
    }

    pub fn notify_toast(&mut self, title: impl Into<SharedString>, detail: Option<SharedString>, cx: &mut Context<Self>) {
        self.counter += 1;
        self.toast = Some(Toast { title: title.into(), detail, path: None, expanded: false, id: self.counter });
        cx.notify();
    }

    /// A toast about a file or folder: the path gets its own shortened line.
    pub fn notify_toast_path(&mut self, title: impl Into<SharedString>, path: &Path, cx: &mut Context<Self>) {
        self.counter += 1;
        let path = Some(wrappable_path(path).into());
        self.toast = Some(Toast { title: title.into(), detail: None, path, expanded: false, id: self.counter });
        cx.notify();
    }

    /// Shows the toast's full path, or shortens it again.
    pub fn toggle_toast_path(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = &mut self.toast {
            t.expanded = !t.expanded;
            cx.notify();
        }
    }

    pub fn dismiss_toast(&mut self, cx: &mut Context<Self>) {
        self.toast = None;
        cx.notify();
    }

    // ---- scanning -------------------------------------------------------

    /// Scans `root`. A saved scan joins that location's history; a temporary
    /// one replaces the previous temporary scan and is discarded on quit.
    pub fn start_scan(&mut self, root: PathBuf, temporary: bool, cx: &mut Context<Self>) {
        if self.try_start_scan(root, temporary, cx).is_none() {
            self.notify_toast("A scan is already running.", None, cx);
        }
    }

    /// Like [`start_scan`](Self::start_scan) but quiet when a scan is already
    /// running: returns the new scan's job id, or `None` if busy.
    pub fn try_start_scan(&mut self, root: PathBuf, temporary: bool, cx: &mut Context<Self>) -> Option<u64> {
        self.try_start_scan_with(root, ScanOptions { temporary, scheduled: false, background: false }, false, cx)
    }

    /// Starts a scan with explicit [`ScanOptions`]. When `quiet` is true (a
    /// scheduled background scan), the user's current location/selection is
    /// left undisturbed if they are looking at another location.
    pub fn try_start_scan_with(
        &mut self,
        root: PathBuf,
        opts: ScanOptions,
        quiet: bool,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        if self.is_scanning() {
            return None;
        }
        self.banner = None;
        self.next_job += 1;
        let id = self.next_job;
        let progress = Arc::new(Progress::default());
        let handle = diskdiff_engine::scan::spawn_scan_with(self.store.clone(), root.clone(), opts, progress.clone());
        self.job = Some(ScanJob { id, root: root.clone(), progress: progress.clone() });
        self.jobs.started(id, root.clone(), opts.temporary, progress);
        cx.notify();
        cx.spawn(async move |this, cx| {
            while !handle.is_finished() {
                cx.background_executor().timer(Duration::from_millis(150)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
            let result = handle.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the scanner crashed")));
            let _ = this.update(cx, |this, cx| this.finish_scan(root, opts, quiet, result, cx));
        })
        .detach();
        Some(id)
    }

    fn finish_scan(
        &mut self,
        root: PathBuf,
        opts: ScanOptions,
        quiet: bool,
        result: anyhow::Result<diskdiff_engine::ScanOutcome>,
        cx: &mut Context<Self>,
    ) {
        let temporary = opts.temporary;
        let cancelled = self.job.as_ref().is_some_and(|j| j.progress.cancelled());
        let id = self.job.take().map_or(0, |j| j.id);
        self.jobs.finished(diskdiff_ipc::FinishedJob {
            job: id,
            root: root.clone(),
            temporary,
            scan_id: result.as_ref().ok().map(|o| o.scan_id),
            cancelled,
            error: match &result {
                Err(e) if !cancelled => Some(format!("{e:#}")),
                _ => None,
            },
        });
        match result {
            Ok(out) => {
                if temporary {
                    // Only one temporary scan at a time.
                    let old: Vec<i64> =
                        self.scans.iter().filter(|s| s.temporary && s.id != out.scan_id).map(|s| s.id).collect();
                    if !old.is_empty() {
                        let _ = self.store.delete_scans(&old);
                    }
                } else {
                    self.track_location(&root, cx);
                }
                if opts.scheduled {
                    let now = schedule::now_unix();
                    let rec = self.schedule_status.runs.entry(root.clone()).or_default();
                    rec.last_attempt_at = Some(now);
                    rec.last_success_at = Some(now);
                    rec.ok = true;
                    rec.message = "Completed".into();
                    self.schedule_status.save();
                }
                self.reload_scans();
                self.data_version += 1;
                let same_location = self.location.as_ref() == Some(&root) || self.location.is_none();
                if !quiet || same_location {
                    self.location = Some(root.clone());
                    if !temporary {
                        self.settings.location = Some(root);
                        self.settings.save();
                    }
                    self.current = Some(out.scan_id);
                    self.compare = self.default_compare();
                }
                if !temporary && !cancelled && self.settings.retention.enabled {
                    self.run_retention(None, cx).detach();
                }
            }
            Err(_) if cancelled => {}
            Err(e) => {
                if opts.scheduled {
                    let rec = self.schedule_status.runs.entry(root).or_default();
                    rec.last_attempt_at = Some(schedule::now_unix());
                    rec.ok = false;
                    rec.message = format!("Failed: {e}");
                    self.schedule_status.save();
                } else {
                    self.banner = Some(format!("Scan failed: {e}").into());
                }
            }
        }
        cx.notify();
    }

    pub fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = &self.job {
            job.progress.cancel();
            cx.notify();
        } else if let Some(ext) = &mut self.external_scan {
            ext.cancelling = true;
            schedule::cancel_external_scan();
            cx.notify();
        }
    }

    // ---- managing scans --------------------------------------------------

    /// Deletes scans in the background; the dedup store only touches the
    /// nodes those scans owned, so this is quick even for big scans.
    pub fn delete_scans(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) -> Task<()> {
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move { store.delete_scans(&ids) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(e) = result {
                    this.notify_toast("Couldn’t delete scans", Some(e.to_string().into()), cx);
                }
                this.after_store_change(cx);
            });
        })
    }

    pub fn after_store_change(&mut self, cx: &mut Context<Self>) {
        self.reload_scans();
        self.data_version += 1;
        if self.current.is_some_and(|id| self.scan(id).is_none()) {
            self.select_newest();
        } else if self.compare.is_some_and(|id| self.scan(id).is_none()) {
            self.compare = self.default_compare();
        }
        cx.notify();
    }

    // ---- reading ---------------------------------------------------------

    /// Lists `abs` comparing with folder `prev` of the compare scan.
    pub fn listing_against(&self, abs: &Path, prev: &Path) -> anyhow::Result<diskdiff_engine::Listing> {
        let cur = self.current_scan().ok_or_else(|| anyhow::anyhow!("no scan selected"))?;
        let cmp = if self.comparing() { self.compare_scan() } else { None };
        query::list_against(&self.store, cur, cmp, abs, prev)
    }

    pub fn listing(&self, abs: &Path) -> anyhow::Result<diskdiff_engine::Listing> {
        let cur = self.current_scan().ok_or_else(|| anyhow::anyhow!("no scan selected"))?;
        let cmp = if self.comparing() { self.compare_scan() } else { None };
        query::list(&self.store, cur, cmp, abs)
    }

    /// Re-checks Full Disk Access (macOS). Cheap; called on launch and focus.
    pub fn check_access(&mut self, cx: &mut Context<Self>) {
        let ok = diskdiff_engine::platform::has_full_access();
        if self.full_access != Some(ok) {
            self.full_access = Some(ok);
            cx.notify();
        }
    }

    /// Refreshes connected Android devices via ADB on a background thread.
    pub fn refresh_adb_devices(&mut self, cx: &mut Context<Self>) {
        if self.adb_refreshing {
            return;
        }
        self.adb_refreshing = true;
        let task = cx.background_executor().spawn(async move { adb::list_devices() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |s, cx| {
                s.adb_refreshing = false;
                match result {
                    Ok(Some(devs)) => {
                        let mut changed_names = false;
                        for d in &devs {
                            if d.state == adb::DeviceState::Ready
                                && s.settings.device_names.get(&d.serial) != Some(&d.name)
                            {
                                s.settings.device_names.insert(d.serial.clone(), d.name.clone());
                                changed_names = true;
                            }
                        }
                        if changed_names {
                            s.settings.save();
                        }
                        let changed = s.adb_available != Some(true) || s.adb_devices != devs;
                        s.adb_available = Some(true);
                        s.adb_devices = devs;
                        if changed || changed_names {
                            cx.notify();
                        }
                    }
                    Ok(None) => {
                        let changed = s.adb_available != Some(false) || !s.adb_devices.is_empty();
                        s.adb_available = Some(false);
                        s.adb_devices.clear();
                        if changed {
                            cx.notify();
                        }
                    }
                    Err(_) => {
                        if s.adb_available.is_none() {
                            s.adb_available = Some(true);
                        }
                    }
                }
            });
        })
        .detach();
    }

    pub fn location_name(&self, p: &Path) -> String {
        location_name_with(p, &self.settings.device_names)
    }

    pub fn location_detail(&self, p: &Path) -> String {
        location_detail_with(p, &self.settings.device_names)
    }

    pub fn display_path(&self, p: &Path) -> String {
        if let Some(t) = adb::parse(p) {
            let name = self.settings.device_names.get(&t.serial).map(String::as_str);
            return adb::display_path(p, name).unwrap_or_else(|| p.display().to_string());
        }
        p.display().to_string()
    }
}

/// Bytes in use on the scanned volume at scan time, as System Settings shows
/// it; scans without volume info fall back to what the scanner counted.
pub fn used_bytes(s: &ScanInfo) -> u64 {
    if s.disk_total > 0 { s.disk_used() } else { s.size }
}

/// "Root" for `/`, friendly name for Android devices, else the last path segment.
pub fn location_name_with(p: &Path, device_names: &HashMap<String, String>) -> String {
    if let Some(t) = adb::parse(p) {
        let dev = device_names
            .get(&t.serial)
            .cloned()
            .unwrap_or_else(|| format!("Android ({})", t.serial));
        if t.remote_path == "/storage/emulated/0"
            || t.remote_path == "/sdcard"
            || t.remote_path == "/storage/self/primary"
        {
            return dev;
        }
        if t.is_storage_root() {
            return format!("{dev} · {}", t.storage_label());
        }
        return t
            .remote_path
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(&dev)
            .to_owned();
    }
    if p.parent().is_none() {
        return if cfg!(windows) { p.display().to_string() } else { "Startup Disk".into() };
    }
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

/// Parent directory shown as secondary detail, empty for local roots.
pub fn location_detail_with(p: &Path, device_names: &HashMap<String, String>) -> String {
    if let Some(t) = adb::parse(p) {
        if t.is_storage_root() {
            return format!("Android · {}", t.storage_label());
        }
        let dev = device_names
            .get(&t.serial)
            .cloned()
            .unwrap_or_else(|| format!("Android ({})", t.serial));
        return format!("{dev} · {}", t.remote_path);
    }
    match p.parent() {
        Some(parent) => parent.display().to_string(),
        None => String::new(),
    }
}

/// "Finder" or "File Explorer".
pub fn file_manager() -> &'static str {
    if cfg!(windows) {
        "File Explorer"
    } else if cfg!(target_os = "macos") {
        "Finder"
    } else {
        "file manager"
    }
}

/// A path that can wrap at its separators: a zero-width space after each `/`
/// (and `\` on Windows) gives the text layout a place to break a path that
/// is otherwise one long word. Display only; never use it as a path.
pub fn wrappable_path(path: &Path) -> String {
    let mut out = String::new();
    for c in path.display().to_string().chars() {
        out.push(c);
        if c == '/' || (cfg!(windows) && c == '\\') {
            out.push('\u{200B}');
        }
    }
    out
}

#[cfg(test)]
mod path_tests {
    use super::wrappable_path;
    // `gpui_kit::*` brings its own `test` macro; use the standard one.
    use core::prelude::v1::test;
    use std::path::Path;

    #[test]
    fn paths_can_wrap_after_each_separator_and_read_the_same() {
        let shown = wrappable_path(Path::new("/data/Projects/app/node_modules"));
        assert_eq!(shown.matches('\u{200B}').count(), 4);
        assert_eq!(shown.replace('\u{200B}', ""), "/data/Projects/app/node_modules");
    }

    #[test]
    fn adb_locations_format_with_device_names() {
        let mut names = std::collections::HashMap::new();
        names.insert("DEV001".to_owned(), "Demo Phone".to_owned());
        let internal = Path::new("adb://DEV001/storage/emulated/0");
        assert_eq!(super::location_name_with(internal, &names), "Demo Phone");
        assert_eq!(super::location_detail_with(internal, &names), "Android · Internal storage");

        let sd = Path::new("adb://DEV001/storage/1A2B-3C4D");
        assert_eq!(super::location_name_with(sd, &names), "Demo Phone · SD card (1A2B-3C4D)");

        let sub = Path::new("adb://DEV001/storage/emulated/0/DCIM");
        assert_eq!(super::location_name_with(sub, &names), "DCIM");
        assert_eq!(super::location_detail_with(sub, &names), "Demo Phone · /storage/emulated/0/DCIM");
    }
}

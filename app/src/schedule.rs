//! Scheduled scans: OS scheduler installation (macOS `launchd`, Linux
//! `systemd` user timers with `crontab` fallback) and the headless
//! `--scheduled-scan` runner.

use crate::format;
use crate::settings::{LocationSchedule, RunRecord, ScanNotify, ScheduleCadence, ScheduleStatus, Settings};
use crate::state::location_name_with;
use crate::status_bar::{self, LiveStatus};
use anyhow::{Context, Result};
use diskdiff_engine::{Progress, RetentionPolicy, ScanOptions, Store, adb, platform, scan};
use diskdiff_ipc::{self as ipc, Request, Response};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Live progress written by a headless scheduled scan so the GUI app can show
/// progress and a Cancel button if opened mid-scan (on Linux and macOS).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalScan {
    pub pid: u32,
    pub root: PathBuf,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub saving: bool,
    pub cancelling: bool,
    pub updated_at: i64,
}

fn external_scan_path() -> PathBuf {
    platform::store_path().with_extension("bg-scan.json")
}

fn external_cancel_path() -> PathBuf {
    platform::store_path().with_extension("bg-cancel")
}

/// Reads the live headless scan state if one is currently active.
/// Ignores stale files left behind after a crash (>15 s without an update).
pub fn read_external_scan() -> Option<ExternalScan> {
    let bytes = std::fs::read(external_scan_path()).ok()?;
    let scan: ExternalScan = serde_json::from_slice(&bytes).ok()?;
    if now_unix().saturating_sub(scan.updated_at) > 15 {
        return None;
    }
    Some(scan)
}

/// Asks a running headless scheduled scan to cancel cleanly.
pub fn cancel_external_scan() {
    let p = external_cancel_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&p, b"cancel");
}

fn write_external_scan(scan: &ExternalScan) {
    let p = external_scan_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(json) = serde_json::to_vec(scan) {
        let tmp = p.with_extension("bg-scan.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(tmp, p);
        }
    }
}

struct ExternalScanGuard;

impl ExternalScanGuard {
    fn new() -> Self {
        let _ = std::fs::remove_file(external_cancel_path());
        ExternalScanGuard
    }
}

impl Drop for ExternalScanGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(external_scan_path());
        let _ = std::fs::remove_file(external_cancel_path());
    }
}

pub const FLAG_SCHEDULED_SCAN: &str = "--scheduled-scan";
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MAC_LABEL: &str = "app.diskdiff.native.schedule";
#[cfg(target_os = "linux")]
const LINUX_UNIT: &str = "diskdiff-scan";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const CRON_BEGIN: &str = "# diskdiff-schedule-start";
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const CRON_END: &str = "# diskdiff-schedule-end";

/// Current state of the OS-level scheduler integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendStatus {
    pub supported: bool,
    pub active: bool,
    pub installed: bool,
    pub backend: String,
    pub detail: String,
}

/// Unique `(weekday_opt, hour, minute)` calendar slot across all enabled locations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CalendarSlot {
    /// `None` = every day; `Some(0..=6)` = Monday..Sunday.
    pub weekday: Option<u8>,
    pub hour: u8,
    pub minute: u8,
}

/// Collects deduplicated calendar slots from the configured location schedules.
fn configured_slots(settings: &Settings) -> Vec<CalendarSlot> {
    let mut set = BTreeSet::new();
    for root in &settings.locations {
        let sched = settings.schedule_for(root);
        let hour = sched.hour.min(23);
        let minute = sched.minute.min(59);
        match sched.cadence {
            ScheduleCadence::Off => {}
            ScheduleCadence::Daily => {
                set.insert(CalendarSlot { weekday: None, hour, minute });
            }
            ScheduleCadence::Weekly { weekday } => {
                set.insert(CalendarSlot { weekday: Some(weekday % 7), hour, minute });
            }
        }
    }
    set.into_iter().collect()
}

/// Returns the executable path the OS scheduler should invoke.
/// On Linux AppImage, returns `$APPIMAGE` rather than the temporary FUSE mount.
pub fn scheduler_executable() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(appimage) = std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|p| p.is_file()) {
        return Ok(appimage);
    }
    std::env::current_exe().context("locate DiskDiff executable")
}

fn active_slots(settings: &Settings) -> Vec<CalendarSlot> {
    if settings.background_scans_enabled {
        configured_slots(settings)
    } else {
        Vec::new()
    }
}

/// Whether the schedule runs an executable that is gone: DiskDiff was moved, or
/// an AppImage was replaced by a newer one with another file name. One that
/// still exists is left alone, so trying out another copy doesn't take over.
pub fn needs_refresh(settings: &Settings) -> bool {
    !active_slots(settings).is_empty() && settings.scheduler_executable.as_deref().is_none_or(|exe| !exe.is_file())
}

/// Installs, updates, or removes the OS scheduler entry to match `settings`.
pub fn sync_os_scheduler(settings: &Settings) -> Result<BackendStatus> {
    let slots = active_slots(settings);
    #[cfg(target_os = "macos")]
    sync_launchd(&slots)?;
    #[cfg(target_os = "linux")]
    sync_linux(&slots)?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = slots;
    Ok(query_os_scheduler(settings))
}

/// Probes current OS scheduler status without modifying it.
pub fn query_os_scheduler(settings: &Settings) -> BackendStatus {
    let configured = !configured_slots(settings).is_empty();
    let allowed = settings.background_scans_enabled && configured;

    #[cfg(target_os = "macos")]
    let (installed, loaded) = {
        let installed = launchd_plist_path().is_some_and(|path| path.exists());
        (installed, allowed && installed && launchd_loaded())
    };

    #[cfg(target_os = "linux")]
    let (installed, loaded) = {
        let systemd_installed = systemd_timer_path().is_some_and(|path| path.exists());
        let cron_installed = read_crontab().is_ok_and(|cron| cron.contains(CRON_BEGIN));
        let timer_active = allowed
            && systemd_installed
            && std::process::Command::new("systemctl")
                .args(["--user", "is-active", "--quiet", &format!("{LINUX_UNIT}.timer")])
                .output()
                .is_ok_and(|out| out.status.success());
        (systemd_installed || cron_installed, timer_active || cron_installed)
    };

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let (installed, loaded) = (false, false);

    let supported = cfg!(any(target_os = "macos", target_os = "linux"));
    let active = allowed && loaded;
    let (title, detail) = if !supported {
        ("Background scans unavailable", "Scheduled background scans are supported on macOS and Linux.")
    } else if active {
        ("Background scans are on", "Runs your schedules even when DiskDiff is closed.")
    } else if allowed {
        let detail = if cfg!(target_os = "macos") {
            "Try enabling again or check System Settings → General → Login Items & Extensions."
        } else {
            "Try enabling again to register the background schedule."
        };
        ("Background schedule is inactive", detail)
    } else if !settings.background_scans_enabled && installed {
        ("Background scans are off", "A background item from an earlier setup is still registered. You can remove it here.")
    } else if !configured {
        ("No background scans scheduled", "Choose Daily or Weekly for a location to set up a schedule.")
    } else {
        ("Background scans are off", "Your schedules are saved. Allow background scans to start using them.")
    };
    BackendStatus { supported, active, installed, backend: title.into(), detail: detail.into() }
}

// ---- macOS launchd --------------------------------------------------------

#[cfg(target_os = "macos")]
fn launchd_plist_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join("Library/LaunchAgents").join(format!("{MAC_LABEL}.plist")))
}

#[cfg(target_os = "macos")]
fn launchd_domain() -> String {
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
}

#[cfg(target_os = "macos")]
fn launchd_loaded() -> bool {
    std::process::Command::new("launchctl")
        .args(["print", &format!("{}/{MAC_LABEL}", launchd_domain())])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(target_os = "macos")]
fn sync_launchd(slots: &[CalendarSlot]) -> Result<()> {
    let plist_path = launchd_plist_path().context("could not find home directory")?;
    let domain = launchd_domain();
    let service = format!("{domain}/{MAC_LABEL}");

    if slots.is_empty() {
        let _ = std::process::Command::new("launchctl").args(["bootout", &service]).output();
        if launchd_loaded() {
            anyhow::bail!("Could not unload the background item.");
        }
        if let Err(e) = std::fs::remove_file(&plist_path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e).with_context(|| format!("remove {}", plist_path.display()));
        }
        return Ok(());
    }

    let exe = scheduler_executable()?;
    let log = platform::data_dir().join("scheduled.log");
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Some(dir) = plist_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let xml = render_launchd_plist(&exe, &log, slots);
    if std::fs::read_to_string(&plist_path).is_ok_and(|existing| existing == xml) && launchd_loaded() {
        return Ok(());
    }
    let _ = std::process::Command::new("launchctl").args(["bootout", &service]).output();
    std::fs::write(&plist_path, xml).with_context(|| format!("write {}", plist_path.display()))?;

    let out = std::process::Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(&plist_path)
        .output()
        .context("enable background schedule")?;
    if !out.status.success() {
        anyhow::bail!(
            "macOS could not load the schedule. Check System Settings → General → Login Items & Extensions."
        );
    }
    Ok(())
}

/// Renders the macOS `launchd` LaunchAgent plist XML.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn render_launchd_plist(exe: &Path, log: &Path, slots: &[CalendarSlot]) -> String {
    let mut intervals = String::new();
    for s in slots {
        intervals.push_str("    <dict>\n");
        if let Some(wd) = s.weekday {
            // launchd Weekday: 0 = Sunday, 1 = Monday .. 6 = Saturday.
            let launchd_wd = (wd + 1) % 7;
            intervals.push_str(&format!("      <key>Weekday</key><integer>{launchd_wd}</integer>\n"));
        }
        intervals.push_str(&format!("      <key>Hour</key><integer>{}</integer>\n", s.hour));
        intervals.push_str(&format!("      <key>Minute</key><integer>{}</integer>\n", s.minute));
        intervals.push_str("    </dict>\n");
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{MAC_LABEL}</string>
  <key>AssociatedBundleIdentifiers</key><string>app.diskdiff.native</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>{FLAG_SCHEDULED_SCAN}</string>
  </array>
  <key>StartCalendarInterval</key>
  <array>
{intervals}  </array>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
  <key>Nice</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        exe = xml_escape(&exe.to_string_lossy()),
        log = xml_escape(&log.to_string_lossy()),
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

// ---- Linux systemd user timer + crontab fallback --------------------------

#[cfg(target_os = "linux")]
fn systemd_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
    Some(base.join("systemd/user"))
}

#[cfg(target_os = "linux")]
fn systemd_service_path() -> Option<PathBuf> {
    Some(systemd_dir()?.join(format!("{LINUX_UNIT}.service")))
}

#[cfg(target_os = "linux")]
fn systemd_timer_path() -> Option<PathBuf> {
    Some(systemd_dir()?.join(format!("{LINUX_UNIT}.timer")))
}

#[cfg(target_os = "linux")]
fn has_systemd_user() -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "status"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.code().is_some_and(|c| c == 0 || c == 3))
}

#[cfg(target_os = "linux")]
fn sync_linux(slots: &[CalendarSlot]) -> Result<()> {
    if slots.is_empty() {
        let timer_exists = systemd_timer_path().is_some_and(|path| path.exists());
        let service_exists = systemd_service_path().is_some_and(|path| path.exists());
        if timer_exists || service_exists {
            sync_systemd(slots)?;
        }
        if read_crontab().is_ok_and(|cron| cron.contains(CRON_BEGIN)) {
            sync_crontab(slots)?;
        }
        return Ok(());
    }
    if has_systemd_user() {
        sync_systemd(slots)
    } else {
        sync_crontab(slots)
    }
}

#[cfg(target_os = "linux")]
fn sync_systemd(slots: &[CalendarSlot]) -> Result<()> {
    let svc_path = systemd_service_path().context("could not locate systemd user directory")?;
    let timer_path = systemd_timer_path().context("could not locate systemd user directory")?;
    let timer_unit = format!("{LINUX_UNIT}.timer");

    if slots.is_empty() {
        let _ = std::process::Command::new("systemctl").args(["--user", "disable", "--now", &timer_unit]).output();
        let _ = std::fs::remove_file(&timer_path);
        let _ = std::fs::remove_file(&svc_path);
        let _ = std::process::Command::new("systemctl").args(["--user", "daemon-reload"]).output();
        return Ok(());
    }

    let exe = scheduler_executable()?;
    if let Some(dir) = svc_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&svc_path, render_systemd_service(&exe))?;
    std::fs::write(&timer_path, render_systemd_timer(slots))?;

    let reload = std::process::Command::new("systemctl").args(["--user", "daemon-reload"]).output()?;
    if !reload.status.success() {
        anyhow::bail!("Could not reload background schedule.");
    }
    let enable = std::process::Command::new("systemctl")
        .args(["--user", "enable", "--now", &timer_unit])
        .output()?;
    if !enable.status.success() {
        anyhow::bail!("Could not enable background schedule.");
    }
    Ok(())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn render_systemd_service(exe: &Path) -> String {
    let escaped = exe.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "[Unit]\n\
         Description=DiskDiff scheduled disk scan\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart=\"{escaped}\" {FLAG_SCHEDULED_SCAN}\n\
         Nice=19\n\
         IOSchedulingClass=idle\n"
    )
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn render_systemd_timer(slots: &[CalendarSlot]) -> String {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let mut lines = String::new();
    for s in slots {
        match s.weekday {
            None => lines.push_str(&format!("OnCalendar=*-*-* {:02}:{:02}:00\n", s.hour, s.minute)),
            Some(wd) => lines.push_str(&format!("OnCalendar={} *-*-* {:02}:{:02}:00\n", DAYS[(wd % 7) as usize], s.hour, s.minute)),
        }
    }
    format!(
        "[Unit]\n\
         Description=Schedule periodic DiskDiff scans\n\n\
         [Timer]\n\
         {lines}\
         Persistent=true\n\
         AccuracySec=1min\n\n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

#[cfg(target_os = "linux")]
fn read_crontab() -> Result<String> {
    let out = std::process::Command::new("crontab").arg("-l").output().context("run crontab -l")?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Ok(String::new())
    }
}

#[cfg(target_os = "linux")]
fn sync_crontab(slots: &[CalendarSlot]) -> Result<()> {
    use std::io::Write;
    let existing = read_crontab().unwrap_or_default();
    let exe = scheduler_executable()?;
    let updated = update_crontab_text(&existing, &exe, slots);

    let mut child = std::process::Command::new("crontab")
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("run crontab -")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(updated.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        anyhow::bail!("crontab update failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn update_crontab_text(existing: &str, exe: &Path, slots: &[CalendarSlot]) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut inside = false;
    for line in existing.lines() {
        if line.trim() == CRON_BEGIN {
            inside = true;
            continue;
        }
        if line.trim() == CRON_END {
            inside = false;
            continue;
        }
        if !inside {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    if !slots.is_empty() {
        if !kept.is_empty() {
            kept.push("");
        }
        kept.push(CRON_BEGIN);
        let cmd = shell_quote(&exe.to_string_lossy());
        let mut generated = Vec::new();
        for s in slots {
            // cron weekday: 0 = Sun, 1 = Mon .. 6 = Sat.
            let dow = match s.weekday {
                None => "*".to_string(),
                Some(wd) => ((wd + 1) % 7).to_string(),
            };
            generated.push(format!("{} {} * * {} {} {}", s.minute, s.hour, dow, cmd, FLAG_SCHEDULED_SCAN));
        }
        let mut out = kept.join("\n");
        out.push('\n');
        for g in generated {
            out.push_str(&g);
            out.push('\n');
        }
        out.push_str(CRON_END);
        out.push('\n');
        return out;
    }
    if kept.is_empty() {
        String::new()
    } else {
        let mut out = kept.join("\n");
        out.push('\n');
        out
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ---- due calculation & headless runner ------------------------------------

/// Decides whether `sched` is due at unix timestamp `now`: its latest scheduled
/// time has no successful run since. That catches up on times missed while the
/// computer was off, and a scan shortly before a scheduled time doesn't cancel it.
pub fn is_due(sched: &LocationSchedule, last_success: Option<i64>, now: i64, local_weekday: u8, local_hour: u8, local_min: u8) -> bool {
    const DAY_MINS: i64 = 24 * 60;
    let now_mins = i64::from(local_hour) * 60 + i64::from(local_min);
    let sched_mins = i64::from(sched.hour.min(23)) * 60 + i64::from(sched.minute.min(59));
    let mins_since = match sched.cadence {
        ScheduleCadence::Off => return false,
        ScheduleCadence::Daily => (now_mins - sched_mins).rem_euclid(DAY_MINS),
        ScheduleCadence::Weekly { weekday } => {
            let days = i64::from(local_weekday) - i64::from(weekday % 7);
            (days * DAY_MINS + now_mins - sched_mins).rem_euclid(7 * DAY_MINS)
        }
    };
    let latest_slot = now - now.rem_euclid(60) - mins_since * 60;
    // Never run and no start known: run. Otherwise only times after both count.
    last_success.max(sched.since).is_none_or(|t| t < latest_slot)
}

/// Entry point for `DiskDiff --scheduled-scan [--force] [--root <path>]`.
/// Runs before GPUI initializes so no Dock icon or window appears.
pub fn run_headless(args: &[String]) -> i32 {
    let settings = Settings::load();
    if !settings.background_scans_enabled {
        return 0;
    }
    let force = args.iter().any(|a| a == "--force");
    let target_root = args
        .windows(2)
        .find(|w| w[0] == "--root")
        .map(|w| platform::canonical_root(Path::new(&w[1])));

    let _lock = match acquire_lock() {
        Some(l) => l,
        None => {
            eprintln!("diskdiff: another scheduled scan is already running; skipping");
            return 0;
        }
    };

    let mut status = ScheduleStatus::load();
    let now = now_unix();
    let (local_wd, local_h, local_m) = local_time_parts(now);

    let mut due: Vec<PathBuf> = Vec::new();
    for root in &settings.locations {
        if adb::is_adb(root) {
            continue;
        }
        if let Some(target) = &target_root
            && root != target
        {
            continue;
        }
        let sched = settings.schedule_for(root);
        if target_root.is_none() && !sched.cadence.is_enabled() {
            continue;
        }
        let last_ok = status.runs.get(root).and_then(|r| r.last_success_at);
        if force || target_root.is_some() || is_due(&sched, last_ok, now, local_wd, local_h, local_m) {
            due.push(root.clone());
        }
    }

    if due.is_empty() {
        return 0;
    }

    if settings.skip_on_battery && !force && platform::on_battery() == Some(true) {
        for root in &due {
            let rec = status.runs.entry(root.clone()).or_default();
            rec.last_attempt_at = Some(now);
            rec.ok = true;
            rec.message = "Skipped (on battery)".into();
        }
        status.save();
        eprintln!("diskdiff: skipped scheduled scan while on battery power");
        return 0;
    }

    let store_path = platform::store_path();

    // If the GUI app is already open, delegate quietly over IPC so there is no
    // SQLite lock contention and progress appears in the app's toolbar.
    if matches!(ipc::request(&store_path, &Request::Ping), Ok(Response::Pong { .. })) {
        return run_via_running_app(&store_path, &due, &mut status);
    }

    // Otherwise run headlessly in-process with low CPU/IO priority and the
    // platform's transient scanning indicator (when enabled in settings).
    platform::enter_background_priority();
    let first_name = location_name_with(&due[0], &settings.device_names);
    let live = LiveStatus::new(format!("Scanning {first_name}…"));
    let device_names = settings.device_names.clone();
    let notify_mode = settings.scan_notifications;
    let show_menubar = settings.show_scan_menubar_icon;
    let due_for_worker = due.clone();

    if notify_mode == ScanNotify::StartAndFinish {
        status_bar::notify(
            "DiskDiff scheduled scan",
            &format!("Scanning {} in the background…", first_name),
        );
    }

    let worker = move |live: Arc<LiveStatus>| {
        run_in_process(&store_path, &due_for_worker, &device_names, notify_mode, live)
    };
    let (records, pruned, any_err) = if show_menubar {
        status_bar::run_with_indicator(live, worker)
    } else {
        worker(live)
    };

    for (root, mut rec) in records {
        // A cancelled or failed run doesn't undo the last successful one.
        let previous = status.runs.get(&root).and_then(|r| r.last_success_at);
        rec.last_success_at = rec.last_success_at.or(previous);
        status.runs.insert(root, rec);
    }
    if let Some(count) = pruned {
        status.last_pruned_at = Some(now_unix());
        status.last_pruned_count = count;
    }
    status.save();

    // If the user opened DiskDiff while we were scanning, ask it to reload.
    let _ = ipc::request(&platform::store_path(), &Request::Reload);

    if any_err { 1 } else { 0 }
}

fn run_via_running_app(
    store_path: &Path,
    due: &[PathBuf],
    status: &mut ScheduleStatus,
) -> i32 {
    let mut any_err = false;
    for root in due {
        if !Settings::load().background_scans_enabled {
            break;
        }
        let now = now_unix();
        if !root.is_dir() {
            let rec = status.runs.entry(root.clone()).or_default();
            rec.last_attempt_at = Some(now);
            rec.ok = false;
            rec.message = "Skipped (location unavailable)".into();
            continue;
        }
        let req = Request::Scan { path: root.clone(), temporary: false, scheduled: true };
        let job = match ipc::request(store_path, &req) {
            Ok(Response::Started { job }) => job,
            Ok(Response::Busy { .. }) => {
                let rec = status.runs.entry(root.clone()).or_default();
                rec.last_attempt_at = Some(now);
                rec.ok = false;
                rec.message = "Skipped (another scan was running)".into();
                continue;
            }
            Ok(Response::Error { message }) => {
                any_err = true;
                let rec = status.runs.entry(root.clone()).or_default();
                rec.last_attempt_at = Some(now);
                rec.ok = false;
                rec.message = message;
                continue;
            }
            Err(e) => {
                any_err = true;
                let rec = status.runs.entry(root.clone()).or_default();
                rec.last_attempt_at = Some(now);
                rec.ok = false;
                rec.message = format!("IPC error: {e}");
                continue;
            }
            _ => continue,
        };
        // Wait until the app finishes this scan before sending the next location.
        loop {
            std::thread::sleep(Duration::from_secs(2));
            match ipc::request(store_path, &Request::Status) {
                Ok(Response::Status(st)) => {
                    if st.running.as_ref().is_some_and(|r| r.job == job) {
                        continue;
                    }
                    let rec = status.runs.entry(root.clone()).or_default();
                    rec.last_attempt_at = Some(now_unix());
                    if let Some(last) = st.last.filter(|l| l.job == job) {
                        if last.scan_id.is_some() {
                            rec.last_success_at = Some(now_unix());
                            rec.ok = true;
                            rec.message = "Completed".into();
                        } else if last.cancelled {
                            rec.ok = false;
                            rec.message = "Cancelled".into();
                        } else {
                            any_err = true;
                            rec.ok = false;
                            rec.message = last.error.unwrap_or_else(|| "Failed".into());
                        }
                    } else {
                        rec.ok = true;
                        rec.message = "Completed".into();
                    }
                    break;
                }
                Err(_) => break,
                _ => break,
            }
        }
    }
    status.save();
    if any_err { 1 } else { 0 }
}

fn run_in_process(
    store_path: &Path,
    due: &[PathBuf],
    device_names: &std::collections::HashMap<String, String>,
    notify_mode: ScanNotify,
    live: Arc<LiveStatus>,
) -> (Vec<(PathBuf, RunRecord)>, Option<usize>, bool) {
    let store = match Store::open_shared(store_path) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("diskdiff: could not open store {}: {e:#}", store_path.display());
            let recs = due
                .iter()
                .map(|r| {
                    (
                        r.clone(),
                        RunRecord {
                            last_attempt_at: Some(now_unix()),
                            last_success_at: None,
                            ok: false,
                            message: format!("Could not open database: {e}"),
                        },
                    )
                })
                .collect();
            return (recs, None, true);
        }
    };

    let _bg_guard = ExternalScanGuard::new();
    let mut records = Vec::new();
    let mut any_err = false;
    let mut completed_summary = Vec::new();

    for (idx, root) in due.iter().enumerate() {
        if !Settings::load().background_scans_enabled {
            break;
        }
        if live.is_cancelled() {
            records.push((
                root.clone(),
                RunRecord {
                    last_attempt_at: Some(now_unix()),
                    last_success_at: None,
                    ok: false,
                    message: "Cancelled".into(),
                },
            ));
            continue;
        }
        let name = location_name_with(root, device_names);
        if !root.is_dir() {
            records.push((
                root.clone(),
                RunRecord {
                    last_attempt_at: Some(now_unix()),
                    last_success_at: None,
                    ok: false,
                    message: "Skipped (location unavailable)".into(),
                },
            ));
            continue;
        }

        let title = if due.len() > 1 {
            format!("Scanning {name} ({}/{})…", idx + 1, due.len())
        } else {
            format!("Scanning {name}…")
        };
        live.set_text(&title, "Starting…");

        let progress = Arc::new(Progress::default());
        live.set_progress(Some(progress.clone()));

        let progress_poll = progress.clone();
        let live_poll = live.clone();
        let title_poll = title.clone();
        let root_poll = root.clone();
        let poll_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let poll_stop2 = poll_stop.clone();
        write_external_scan(&ExternalScan {
            pid: std::process::id(),
            root: root_poll.clone(),
            files: 0,
            dirs: 0,
            bytes: 0,
            saving: false,
            cancelling: false,
            updated_at: now_unix(),
        });
        let poller = std::thread::spawn(move || {
            while !poll_stop2.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(350));
                if poll_stop2.load(Relaxed) {
                    break;
                }
                if external_cancel_path().exists() {
                    live_poll.cancel();
                }
                let files = progress_poll.files.load(Relaxed);
                let dirs = progress_poll.dirs.load(Relaxed);
                let bytes = progress_poll.bytes.load(Relaxed);
                let saving = progress_poll.saving.load(Relaxed);
                let cancelling = progress_poll.cancelled() || live_poll.is_cancelled();
                write_external_scan(&ExternalScan {
                    pid: std::process::id(),
                    root: root_poll.clone(),
                    files,
                    dirs,
                    bytes,
                    saving,
                    cancelling,
                    updated_at: now_unix(),
                });
                let detail = if cancelling {
                    "Cancelling…".to_string()
                } else if saving {
                    "Saving snapshot…".to_string()
                } else {
                    format!("{} files · {}", format::count(files), format::bytes(bytes))
                };
                live_poll.set_text(title_poll.clone(), detail);
            }
        });

        let opts = ScanOptions { temporary: false, scheduled: true, background: true };
        let res = scan::scan_with(&store, root, opts, &progress);
        poll_stop.store(true, Relaxed);
        let _ = poller.join();
        live.set_progress(None);

        let now = now_unix();
        match res {
            Ok(out) => {
                completed_summary.push(format!("{name} ({:.0}s)", out.seconds));
                records.push((
                    root.clone(),
                    RunRecord {
                        last_attempt_at: Some(now),
                        last_success_at: Some(now),
                        ok: true,
                        message: "Completed".into(),
                    },
                ));
            }
            Err(_) if progress.cancelled() || live.is_cancelled() => {
                records.push((
                    root.clone(),
                    RunRecord {
                        last_attempt_at: Some(now),
                        last_success_at: None,
                        ok: false,
                        message: "Cancelled".into(),
                    },
                ));
            }
            Err(e) => {
                any_err = true;
                eprintln!("diskdiff: scheduled scan of {} failed: {e:#}", root.display());
                records.push((
                    root.clone(),
                    RunRecord {
                        last_attempt_at: Some(now),
                        last_success_at: None,
                        ok: false,
                        message: format!("Failed: {e}"),
                    },
                ));
            }
        }
    }

    let mut pruned = None;
    if !completed_summary.is_empty() && !live.is_cancelled() && Settings::load().retention.enabled {
        match store.prune_automatically(now_unix(), || {
            let latest = Settings::load();
            if !latest.background_scans_enabled || live.is_cancelled() {
                return RetentionPolicy::default();
            }
            let policy: RetentionPolicy = (&latest.retention).into();
            if policy.enabled {
                live.set_text("Cleaning up old scans…", "Your files stay on disk");
            }
            policy
        }) {
            Ok(out) if out.deleted_scans > 0 => {
                pruned = Some(out.deleted_scans);
            }
            Ok(_) => {}
            Err(e) => eprintln!("diskdiff: retention prune failed: {e:#}"),
        }
    }

    if !completed_summary.is_empty() && matches!(notify_mode, ScanNotify::Finish | ScanNotify::StartAndFinish) {
        let mut msg = completed_summary.join(", ");
        if let Some(n) = pruned {
            msg.push_str(&format!(" · deleted {n} old scan{}", if n == 1 { "" } else { "s" }));
        }
        status_bar::notify("DiskDiff scan complete", &msg);
    }

    (records, pruned, any_err)
}

// ---- lock file ------------------------------------------------------------

struct LockGuard {
    #[cfg(unix)]
    _file: std::fs::File,
    #[cfg(not(unix))]
    path: PathBuf,
}

#[cfg(not(unix))]
impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn acquire_lock() -> Option<LockGuard> {
    let path = platform::store_path().with_extension("scheduled.lock");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path).ok()?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return None;
        }
        Some(LockGuard { _file: file })
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new().create_new(true).write(true).open(&path).ok()?;
        Some(LockGuard { path })
    }
}

pub fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Local `(weekday 0=Mon..6=Sun, hour 0..=23, minute 0..=59)`.
fn local_time_parts(unix: i64) -> (u8, u8, u8) {
    #[cfg(unix)]
    {
        let t = unix as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&t, &mut tm) };
        // tm_wday: 0 = Sun, 1 = Mon .. 6 = Sat -> convert to 0 = Mon .. 6 = Sun.
        let wd = ((tm.tm_wday + 6) % 7) as u8;
        (wd, tm.tm_hour.clamp(0, 23) as u8, tm.tm_min.clamp(0, 59) as u8)
    }
    #[cfg(not(unix))]
    {
        let days = unix.div_euclid(86_400);
        let secs = unix.rem_euclid(86_400);
        let wd = ((days + 3).rem_euclid(7)) as u8;
        (wd, (secs / 3600) as u8, ((secs % 3600) / 60) as u8)
    }
}

/// Human summary of a location's schedule, e.g. `"Daily at 03:00"` or `"Weekly · Sun 03:00"`.
pub fn summary_text(s: &LocationSchedule) -> String {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    match s.cadence {
        ScheduleCadence::Off => "Off".into(),
        ScheduleCadence::Daily => format!("Daily at {:02}:{:02}", s.hour.min(23), s.minute.min(59)),
        ScheduleCadence::Weekly { weekday } => {
            format!("Weekly · {} {:02}:{:02}", DAYS[(weekday % 7) as usize], s.hour.min(23), s.minute.min(59))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn saved_schedules_are_inactive_until_background_scans_are_allowed() {
        let mut settings = Settings::default();
        let root = settings.locations[0].clone();
        settings.schedules.insert(root, LocationSchedule {
            cadence: ScheduleCadence::Daily,
            ..LocationSchedule::default()
        });
        let mut legacy = serde_json::to_value(settings).unwrap();
        legacy.as_object_mut().unwrap().remove("background_scans_enabled");
        let mut restored: Settings = serde_json::from_value(legacy).unwrap();
        assert_eq!(configured_slots(&restored).len(), 1);
        assert!(active_slots(&restored).is_empty());

        restored.background_scans_enabled = true;
        assert_eq!(active_slots(&restored), configured_slots(&restored));
        restored.background_scans_enabled = false;
        assert!(active_slots(&restored).is_empty());
        assert_eq!(configured_slots(&restored).len(), 1);
    }

    #[test]
    fn one_schedule_can_cover_every_location() {
        let daily = |hour| LocationSchedule { cadence: ScheduleCadence::Daily, hour, ..Default::default() };
        let (project, photos) = (PathBuf::from("Project"), PathBuf::from("Photos"));
        let mut settings = Settings { locations: vec![project.clone(), photos.clone()], ..Settings::default() };
        settings.schedules.insert(project.clone(), daily(9));
        settings.shared_schedule = daily(20);
        let hours = |s: &Settings| configured_slots(s).iter().map(|x| x.hour).collect::<Vec<_>>();
        assert_eq!(hours(&settings), [9]);
        assert!(!settings.schedule_for(&photos).cadence.is_enabled());

        settings.same_schedule = true;
        assert_eq!(hours(&settings), [20]);
        assert_eq!(settings.schedule_for(&photos), settings.schedule_for(&project));
        settings.locations.clear();
        assert!(hours(&settings).is_empty());
    }

    #[test]
    fn schedule_is_refreshed_once_its_executable_is_gone() {
        let exe = std::env::current_exe().unwrap();
        let gone = exe.with_file_name("DiskDiff_1.AppImage");
        let mut settings = Settings { scheduler_executable: Some(exe), ..Settings::default() };
        let root = settings.locations[0].clone();
        let daily = LocationSchedule { cadence: ScheduleCadence::Daily, ..LocationSchedule::default() };
        settings.schedules.insert(root, daily);
        settings.background_scans_enabled = true;
        assert!(!needs_refresh(&settings));

        settings.scheduler_executable = Some(gone);
        assert!(needs_refresh(&settings));
        // Never registers anything the user turned off.
        settings.background_scans_enabled = false;
        assert!(!needs_refresh(&settings));
    }

    #[test]
    fn renders_launchd_plist_with_sunday_and_daily_slots() {
        let slots = vec![
            CalendarSlot { weekday: None, hour: 3, minute: 0 },
            // Sunday (6 in Mon=0..Sun=6 -> 0 in launchd).
            CalendarSlot { weekday: Some(6), hour: 21, minute: 30 },
        ];
        let xml = render_launchd_plist(
            Path::new("/Applications/DiskDiff.app/Contents/MacOS/DiskDiff"),
            Path::new("/tmp/scheduled.log"),
            &slots,
        );
        assert!(xml.contains("<string>app.diskdiff.native.schedule</string>"));
        assert!(xml.contains("<key>AssociatedBundleIdentifiers</key><string>app.diskdiff.native</string>"));
        assert!(xml.contains("<string>--scheduled-scan</string>"));
        assert!(xml.contains("<key>LowPriorityIO</key><true/>"));
        assert!(xml.contains("<key>Weekday</key><integer>0</integer>"));
        assert!(xml.contains("<key>Hour</key><integer>21</integer>"));
        assert!(xml.contains("<key>Minute</key><integer>30</integer>"));
    }

    #[test]
    fn renders_systemd_units_and_updates_crontab_cleanly() {
        let slots = vec![
            CalendarSlot { weekday: None, hour: 3, minute: 15 },
            CalendarSlot { weekday: Some(0), hour: 9, minute: 0 }, // Monday
        ];
        let svc = render_systemd_service(Path::new("/opt/DiskDiff.AppImage"));
        assert!(svc.contains("ExecStart=\"/opt/DiskDiff.AppImage\" --scheduled-scan"));
        assert!(svc.contains("IOSchedulingClass=idle"));

        let timer = render_systemd_timer(&slots);
        assert!(timer.contains("OnCalendar=*-*-* 03:15:00"));
        assert!(timer.contains("OnCalendar=Mon *-*-* 09:00:00"));
        assert!(timer.contains("Persistent=true"));

        let existing = "0 * * * * /usr/bin/backup\n";
        let cron = update_crontab_text(existing, Path::new("/usr/bin/diskdiff"), &slots);
        assert!(cron.contains("/usr/bin/backup"));
        assert!(cron.contains("15 3 * * * '/usr/bin/diskdiff' --scheduled-scan"));
        assert!(cron.contains("0 9 * * 1 '/usr/bin/diskdiff' --scheduled-scan"));

        // Removing all slots preserves existing user cron entries.
        let cleared = update_crontab_text(&cron, Path::new("/usr/bin/diskdiff"), &[]);
        assert_eq!(cleared, "0 * * * * /usr/bin/backup\n");
    }

    #[test]
    fn due_logic_prevents_double_runs_and_catches_up_missed_days() {
        let daily = LocationSchedule { cadence: ScheduleCadence::Daily, hour: 3, ..Default::default() };
        let now = 1_800_000_000;
        // Never run before -> due.
        assert!(is_due(&daily, None, now, 2, 10, 0));
        // Ran 2 hours ago -> not due.
        assert!(!is_due(&daily, Some(now - 7200), now, 2, 10, 0));
        // Ran 15 hours ago and past 03:00 -> due.
        assert!(is_due(&daily, Some(now - 15 * 3600), now, 2, 4, 0));
        // Ran 15 hours ago but before 03:00 -> not due yet.
        assert!(!is_due(&daily, Some(now - 15 * 3600), now, 2, 2, 30));
        // Missed a full day (25 hours ago) -> catch up regardless of clock.
        assert!(is_due(&daily, Some(now - 25 * 3600), now, 2, 2, 30));
    }

    #[test]
    fn a_scan_shortly_before_the_scheduled_time_does_not_cancel_it() {
        let now = 1_800_000_000;
        let daily = LocationSchedule { cadence: ScheduleCadence::Daily, hour: 17, minute: 30, since: None };
        // "Scan now" at 17:01, then the schedule fires at 17:30.
        assert!(is_due(&daily, Some(now - 29 * 60), now, 5, 17, 30));
        // It ran: another location's time later that day doesn't run it again.
        assert!(!is_due(&daily, Some(now - 3600), now, 5, 18, 45));

        // Saturday (5) 17:30, scanned on Friday; not due again on Sunday.
        let weekly = LocationSchedule { cadence: ScheduleCadence::Weekly { weekday: 5 }, hour: 17, minute: 30, since: None };
        assert!(is_due(&weekly, Some(now - 86_400), now, 5, 17, 30));
        assert!(!is_due(&weekly, Some(now - 86_400), now, 6, 17, 40));
        // Set up an hour ago and never run: another location's time doesn't start it.
        let new = LocationSchedule { since: Some(now - 3600), ..weekly.clone() };
        assert!(!is_due(&new, None, now, 0, 3, 0));
        assert!(is_due(&new, None, now, 5, 17, 30));
        // Missed on Saturday because the Mac was off: caught up on Monday.
        assert!(is_due(&weekly, Some(now - 6 * 86_400), now, 0, 9, 0));
    }
}

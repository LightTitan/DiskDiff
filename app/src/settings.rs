//! Preferences that survive a relaunch, stored as JSON next to the database.

use diskdiff_engine::RetentionPolicy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// How often a location is scanned automatically.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleCadence {
    #[default]
    Off,
    Daily,
    /// `weekday`: 0 = Monday .. 6 = Sunday.
    Weekly { weekday: u8 },
}

impl ScheduleCadence {
    pub fn is_enabled(self) -> bool {
        !matches!(self, ScheduleCadence::Off)
    }
}

/// Per-location scheduled scan configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocationSchedule {
    pub cadence: ScheduleCadence,
    /// Local hour 0..=23.
    pub hour: u8,
    /// Local minute 0..=59.
    pub minute: u8,
}

impl Default for LocationSchedule {
    fn default() -> Self {
        LocationSchedule { cadence: ScheduleCadence::Off, hour: 3, minute: 0 }
    }
}

/// Desktop notification preference for scheduled background scans (Linux).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanNotify {
    Off,
    Finish,
    #[default]
    StartAndFinish,
}

/// Automatic Time Machine–style scan thinning settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionSettings {
    pub enabled: bool,
    pub keep_daily_days: u32,
    pub keep_weekly_weeks: u32,
    pub keep_monthly_months: u32,
}

impl Default for RetentionSettings {
    fn default() -> Self {
        let d = RetentionPolicy::default();
        RetentionSettings {
            enabled: d.enabled,
            keep_daily_days: d.keep_daily_days,
            keep_weekly_weeks: d.keep_weekly_weeks,
            keep_monthly_months: d.keep_monthly_months,
        }
    }
}

impl From<RetentionSettings> for RetentionPolicy {
    fn from(r: RetentionSettings) -> Self {
        RetentionPolicy {
            enabled: r.enabled,
            keep_daily_days: r.keep_daily_days,
            keep_weekly_weeks: r.keep_weekly_weeks,
            keep_monthly_months: r.keep_monthly_months,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Scan locations, each with its own history.
    pub locations: Vec<PathBuf>,
    pub location: Option<PathBuf>,
    /// Plot free space instead of used space.
    pub graph_free: bool,
    /// Compute exact recursive churn per folder in the background.
    pub deep_activity: bool,
    /// Suggestions the user hid: (location, kind, path).
    pub hidden: Vec<(String, String, String)>,
    /// Sidebar favorites. `None` until first set up from the usual Finder defaults.
    pub favorites: Option<Vec<PathBuf>>,
    pub show_sidebar: bool,
    pub sidebar_width: f32,
    /// Last known friendly names of Android devices, keyed by ADB serial.
    pub device_names: HashMap<String, String>,
    /// Per-location scheduled scan settings.
    pub schedules: HashMap<PathBuf, LocationSchedule>,
    /// Explicit permission to register and run the OS background scheduler.
    pub background_scans_enabled: bool,
    /// The executable the OS scheduler was last told to run.
    pub scheduler_executable: Option<PathBuf>,
    /// Skip scheduled scans while running on battery power.
    pub skip_on_battery: bool,
    /// macOS: show a temporary menu bar icon while a scheduled scan runs.
    pub show_scan_menubar_icon: bool,
    /// Linux: when to send desktop notifications for scheduled scans.
    pub scan_notifications: ScanNotify,
    /// Time Machine–style automatic scan thinning.
    pub retention: RetentionSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            locations: vec![default_location()],
            location: None,
            graph_free: false,
            deep_activity: true,
            hidden: Vec::new(),
            favorites: None,
            show_sidebar: true,
            sidebar_width: crate::sidebar::DEFAULT_WIDTH,
            device_names: HashMap::new(),
            schedules: HashMap::new(),
            background_scans_enabled: false,
            scheduler_executable: None,
            skip_on_battery: true,
            show_scan_menubar_icon: true,
            scan_notifications: ScanNotify::StartAndFinish,
            retention: RetentionSettings::default(),
        }
    }
}

/// The whole startup disk: the scan most people want first.
pub fn default_location() -> PathBuf {
    if cfg!(windows) { PathBuf::from("C:\\") } else { PathBuf::from("/") }
}

impl Settings {
    /// Next to the store, so a `DISKDIFF_DB` demo store gets its own settings.
    pub fn path() -> PathBuf {
        match std::env::var_os("DISKDIFF_DB") {
            Some(db) => PathBuf::from(db).with_extension("settings.json"),
            None => diskdiff_engine::platform::data_dir().join("settings.json"),
        }
    }

    pub fn load() -> Settings {
        std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = self.try_save();
    }

    pub fn try_save(&self) -> anyhow::Result<()> {
        let p = Self::path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(tmp, p)?;
        Ok(())
    }

    pub fn schedule_for(&self, root: &Path) -> LocationSchedule {
        self.schedules.get(root).cloned().unwrap_or_default()
    }
}

/// Last-run outcome for one scheduled location, stored separately from
/// `settings.json` so background runs never race with GUI preference writes.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunRecord {
    pub last_attempt_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub message: String,
    pub ok: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleStatus {
    pub runs: HashMap<PathBuf, RunRecord>,
    pub last_pruned_at: Option<i64>,
    pub last_pruned_count: usize,
}

impl ScheduleStatus {
    pub fn path() -> PathBuf {
        match std::env::var_os("DISKDIFF_DB") {
            Some(db) => PathBuf::from(db).with_extension("schedule-status.json"),
            None => diskdiff_engine::platform::data_dir().join("schedule-status.json"),
        }
    }

    pub fn load() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let p = Self::path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(tmp, p);
            }
        }
    }
}

//! Time Machine–style scan thinning (Grandfather–Father–Son retention).
//!
//! Daily scheduled scans stay manageable over years when older snapshots are
//! thinned to one per week and then one per month, while preserving:
//! * every **pinned** scan,
//! * the **newest** saved scan of each location,
//! * every scan within the recent daily window,
//! * one scan per ISO calendar week in the weekly window,
//! * one scan per calendar month in the monthly window.
//!
//! Temporary scans are untouched (they have their own session lifecycle).

use crate::store::ScanInfo;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400;

/// How long one location's scans are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeepLimits {
    /// Keep every scan within the last `daily_days` days.
    pub daily_days: u32,
    /// Beyond the daily window, keep 1 scan per calendar week for this many weeks.
    pub weekly_weeks: u32,
    /// Beyond the weekly window, keep 1 scan per calendar month for this many months.
    pub monthly_months: u32,
}

impl Default for KeepLimits {
    fn default() -> Self {
        KeepLimits { daily_days: 7, weekly_weeks: 4, monthly_months: 12 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub enabled: bool,
    /// Only scans of these locations are ever deleted; none are by default.
    pub locations: Vec<(PathBuf, KeepLimits)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrunePlan {
    /// Scan IDs to delete, oldest first.
    pub delete: Vec<i64>,
    /// Number of saved (non-temporary) scans of the policy's locations that will remain.
    pub kept: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    pub deleted_scans: usize,
    pub freed_nodes: u64,
}

/// Computes which saved scans would be removed under `policy` at unix time `now`.
/// Pure and deterministic so the UI can preview cleanup without touching SQLite.
pub fn plan_prune(scans: &[ScanInfo], policy: &RetentionPolicy, now: i64) -> PrunePlan {
    let mut by_root: HashMap<&Path, (KeepLimits, Vec<&ScanInfo>)> = HashMap::new();
    let mut total_saved = 0usize;
    for s in scans.iter().filter(|s| !s.temporary) {
        let root = Path::new(&s.root);
        let Some(&(_, rules)) = policy.locations.iter().find(|(l, _)| l == root) else { continue };
        total_saved += 1;
        by_root.entry(root).or_insert((rules, Vec::new())).1.push(s);
    }

    let mut to_delete: Vec<(i64, i64)> = Vec::new();
    for (rules, mut group) in by_root.into_values() {
        let daily_cutoff = now - i64::from(rules.daily_days) * DAY;
        let weekly_cutoff = daily_cutoff - i64::from(rules.weekly_weeks) * 7 * DAY;
        let monthly_cutoff = weekly_cutoff - i64::from(rules.monthly_months) * 30 * DAY;
        // Newest first so the newest scan in each bucket is the one kept.
        group.sort_by_key(|s| std::cmp::Reverse((s.finished_at, s.id)));
        let mut seen_weeks: HashSet<(i32, u32)> = HashSet::new();
        let mut seen_months: HashSet<(i32, u32)> = HashSet::new();

        for (ix, s) in group.iter().enumerate() {
            let t = s.finished_at;
            if ix == 0 || s.pinned || t >= daily_cutoff {
                // Always keep newest per location, pinned scans, and scans in the daily window.
                if t < daily_cutoff && t >= weekly_cutoff {
                    seen_weeks.insert(iso_week_key(t));
                } else if t < weekly_cutoff && t >= monthly_cutoff {
                    seen_months.insert(month_key(t));
                }
                continue;
            }
            if t >= weekly_cutoff {
                if !seen_weeks.insert(iso_week_key(t)) {
                    to_delete.push((t, s.id));
                }
            } else if t >= monthly_cutoff {
                if !seen_months.insert(month_key(t)) {
                    to_delete.push((t, s.id));
                }
            } else {
                to_delete.push((t, s.id));
            }
        }
    }

    to_delete.sort_unstable();
    let delete: Vec<i64> = to_delete.into_iter().map(|(_, id)| id).collect();
    let kept = total_saved.saturating_sub(delete.len());
    PrunePlan { delete, kept }
}

/// UTC calendar `(year, month)` for monthly bucketing.
fn month_key(unix: i64) -> (i32, u32) {
    let (y, m, _) = civil_date(unix);
    (y, m)
}

/// UTC ISO-8601 week key `(week_year, week_number)` for weekly bucketing.
fn iso_week_key(unix: i64) -> (i32, u32) {
    let days = unix.div_euclid(DAY);
    // 1970-01-01 was a Thursday (weekday 3 where Monday = 0).
    let weekday = (days + 3).rem_euclid(7);
    // Shift to Thursday of the same ISO week: that Thursday's year IS the ISO week-year.
    let thursday = days + (3 - weekday);
    let (y, _, _) = civil_date(thursday * DAY);
    let jan1 = days_from_civil(y, 1, 1);
    let week = ((thursday - jan1) / 7) as u32 + 1;
    (y, week)
}

/// Howard Hinnant's civil-from-days algorithm (UTC).
fn civil_date(unix: i64) -> (i32, u32, u32) {
    let z = unix.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = i64::from(m) + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(id: i64, root: &str, finished_at: i64, pinned: bool, temporary: bool) -> ScanInfo {
        ScanInfo {
            id,
            root: root.into(),
            started_at: finished_at - 10,
            finished_at,
            pinned,
            temporary,
            ..Default::default()
        }
    }

    fn policy(locations: &[&str]) -> RetentionPolicy {
        RetentionPolicy {
            enabled: true,
            locations: locations.iter().map(|l| (PathBuf::from(l), KeepLimits::default())).collect(),
        }
    }

    #[test]
    fn only_chosen_locations_are_cleaned_up() {
        let now = 1_800_000_000i64;
        let scans: Vec<ScanInfo> = ["/Disk", "/Downloads", "/Forgotten"]
            .iter()
            .zip([0, 10, 20])
            .flat_map(|(root, id)| [(1, 900), (2, 800), (3, 1)].map(|(n, age)| scan(id + n, root, now - age * DAY, false, false)))
            .collect();
        assert_eq!(plan_prune(&scans, &policy(&[]), now), PrunePlan::default());
        assert_eq!(plan_prune(&scans, &policy(&["/Downloads"]), now), PrunePlan { delete: vec![11, 12], kept: 1 });
        assert_eq!(plan_prune(&scans, &policy(&["/Disk", "/Downloads"]), now).delete.len(), 4);
    }

    #[test]
    fn each_location_follows_its_own_rules() {
        let now = 1_800_000_000i64;
        let scans: Vec<ScanInfo> = ["/Disk", "/Downloads"]
            .iter()
            .zip([0, 100])
            .flat_map(|(root, id)| (1..=20).map(move |age| scan(id + age, root, now - age * DAY, false, false)))
            .collect();
        let mut policy = policy(&["/Disk", "/Downloads"]);
        policy.locations[0].1.daily_days = 30;
        policy.locations[1].1 = KeepLimits { daily_days: 3, weekly_weeks: 0, monthly_months: 0 };
        let plan = plan_prune(&scans, &policy, now);
        // Every scan of the disk stays, only the last 3 days of Downloads do.
        assert_eq!(plan.kept, 23);
        assert_eq!(plan.delete, (104..=120).rev().collect::<Vec<i64>>());
    }

    #[test]
    fn daily_scans_over_two_years_thin_to_bounded_history() {
        let now = 1_800_000_000i64;
        // 450 consecutive daily scans of one location.
        let scans: Vec<ScanInfo> = (0..450)
            .map(|d| scan(d + 1, "/Disk", now - (449 - d) * DAY, false, false))
            .collect();
        let policy = policy(&["/Disk", "/Archive", "/Temp"]);
        let plan = plan_prune(&scans, &policy, now);
        // Should keep ~8 recent daily + ~4 weekly + ~12 monthly = ~23-26 scans out of 450.
        assert!(plan.kept >= 20 && plan.kept <= 28, "kept {} scans", plan.kept);
        assert_eq!(plan.kept + plan.delete.len(), 450);
        // Newest scan is never deleted.
        assert!(!plan.delete.contains(&450));
        // Scans from the last 7 days are never deleted.
        for id in 443..=450 {
            assert!(!plan.delete.contains(&id), "recent scan {id} should be kept");
        }
    }

    #[test]
    fn pinned_and_temporary_and_single_old_scan_are_preserved() {
        let now = 1_800_000_000i64;
        let scans = vec![
            // Very old pinned scan on /Disk.
            scan(1, "/Disk", now - 600 * DAY, true, false),
            // Very old unpinned scan on /Disk.
            scan(2, "/Disk", now - 599 * DAY, false, false),
            // Recent scan on /Disk.
            scan(3, "/Disk", now - DAY, false, false),
            // Only scan on /Archive, even though it's 2 years old: newest per root is kept!
            scan(4, "/Archive", now - 730 * DAY, false, false),
            // Temporary scan: untouched.
            scan(5, "/Temp", now - 500 * DAY, false, true),
        ];
        let policy = policy(&["/Disk", "/Archive", "/Temp"]);
        let plan = plan_prune(&scans, &policy, now);
        assert_eq!(plan.delete, vec![2]);
        assert_eq!(plan.kept, 3);
    }

    #[test]
    fn iso_week_boundaries_group_days_in_same_week() {
        // 2026-12-14 is Monday, 2026-12-20 is Sunday of the same ISO week.
        let mon = days_from_civil(2026, 12, 14) * DAY + 43_200;
        let sun = days_from_civil(2026, 12, 20) * DAY + 43_200;
        let next_mon = days_from_civil(2026, 12, 21) * DAY + 43_200;
        assert_eq!(iso_week_key(mon), iso_week_key(sun));
        assert_ne!(iso_week_key(sun), iso_week_key(next_mon));
    }
}

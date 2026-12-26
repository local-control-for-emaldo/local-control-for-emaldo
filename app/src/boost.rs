// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Manual "emergency charge": charge now for a chosen time, then carry on as
// before. It overrides mode, plan and schedule without changing any of them, so
// there is nothing to restore afterwards. The main fuse guard and the hard
// limits still apply on top.
//
// The end time has its own file: it survives a restart, and saving settings
// cannot revive or cancel it.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

use crate::config::PolicyConfig;
use crate::telemetry::State;

const FILE_NAME: &str = "boost.json";
/// The durations offered, in minutes.
pub const DURATIONS_MIN: [u64; 7] = [15, 30, 60, 120, 180, 240, 300];
const LONGEST_SECS: u64 = 300 * 60;
/// Longest window accepted from a vendor emergency-charge command. The
/// official app turns the switch on with now -> top of the current hour + 48 h
/// (up to ~49 h), so 72 h leaves headroom while still bounding a bogus clock or
/// a corrupted command.
pub const MAX_WINDOW_SECS: u64 = 72 * 3600;

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    /// Start of the window (unix seconds; 0 in legacy files means "now").
    #[serde(default)]
    start: u64,
    until: u64,
}

fn normalized(mut s: Stored) -> Stored {
    if s.until > 0 && s.start == 0 {
        // Old `boost.json` only stored `until`, always from start(minutes, now)
        // with at most the 300-minute UI limit.
        s.start = s.until.saturating_sub(LONGEST_SECS);
    }
    s
}

impl Stored {
    fn valid_length(&self) -> bool {
        self.until > 0 && self.start <= self.until && self.until - self.start <= MAX_WINDOW_SECS
    }
}

pub struct BoostStore {
    path: PathBuf,
    state: RwLock<Stored>,
}

impl BoostStore {
    /// An unreadable file means no charge is running.
    pub fn load(dir: &Path) -> BoostStore {
        let path = dir.join(FILE_NAME);
        let stored: Stored = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        BoostStore {
            path,
            state: RwLock::new(normalized(stored)),
        }
    }

    /// When the running charge ends. An end further off than the longest
    /// accepted window means the clock moved, and is not honoured.
    pub fn active_until(&self, now: u64) -> Option<u64> {
        let s = self.state.read().unwrap();
        (s.valid_length() && s.start <= now && s.until > now).then_some(s.until)
    }

    /// The stored emergency-charge window `(start, end)` while it has not
    /// expired (including a future start). Used to answer the vendor app's
    /// state read. None = off (or expired).
    pub fn window(&self, now: u64) -> Option<(u64, u64)> {
        let s = self.state.read().unwrap();
        (s.valid_length() && s.until > now).then_some((s.start, s.until))
    }

    /// UI/API durations: the fixed whitelist of the Settings buttons.
    pub fn start(&self, minutes: u64, now: u64) -> Result<u64, String> {
        if !DURATIONS_MIN.contains(&minutes) {
            return Err(format!("duration must be one of {DURATIONS_MIN:?} minutes"));
        }
        let until = now + minutes * 60;
        self.save(&Stored { start: now, until })?;
        *self.state.write().unwrap() = Stored { start: now, until };
        Ok(until)
    }

    /// An explicit window from a vendor emergency-charge command. A start in
    /// the past is clamped to now (the app sends "now" and the frame can take
    /// a moment to arrive). Rejects empty, reversed and excessively long
    /// windows so a malformed command cannot pin the battery charging for
    /// days.
    pub fn start_window(&self, start: u64, end: u64, now: u64) -> Result<u64, String> {
        if end <= now {
            return Err("end time must be in the future".into());
        }
        if end <= start {
            return Err("end time must be after start time".into());
        }
        if end - start > MAX_WINDOW_SECS || end - now > MAX_WINDOW_SECS {
            return Err(format!(
                "window longer than {} hours",
                MAX_WINDOW_SECS / 3600
            ));
        }
        if start > now.saturating_add(MAX_WINDOW_SECS) {
            return Err(format!(
                "start time further than {} hours away",
                MAX_WINDOW_SECS / 3600
            ));
        }
        let start = start.max(now);
        let stored = Stored { start, until: end };
        self.save(&stored)?;
        *self.state.write().unwrap() = stored;
        Ok(end)
    }

    /// Stops in memory even if the file cannot be written.
    pub fn stop(&self) -> Result<(), String> {
        *self.state.write().unwrap() = Stored::default();
        self.save(&Stored::default())
    }

    fn save(&self, stored: &Stored) -> Result<(), String> {
        let partial = self.path.with_extension("json.tmp");
        serde_json::to_string(stored)
            .map_err(std::io::Error::from)
            .and_then(|text| std::fs::write(&partial, text))
            .and_then(|_| std::fs::rename(&partial, &self.path))
            .map_err(|e| format!("cannot save {FILE_NAME}: {e}"))
    }
}

/// The setpoint while a charge runs: the charge limit, or 0 once the battery is
/// at its maximum level (held there until the time is up).
pub fn setpoint(policy: &PolicyConfig, st: &State, was: &str) -> (i32, String) {
    let max = policy.optimizer.max_soc_percent;
    if st.battery.modules == 0 && st.battery.capacity_wh == 0.0 {
        return (0, format!("manual charge: no battery data (was: {was})"));
    }
    if st.battery.soc_percent >= max {
        return (
            0,
            format!("manual charge: battery at the {max:.0}% maximum (was: {was})"),
        );
    }
    let watts = policy.charge_limit();
    (
        watts,
        format!("manual charge: charging +{watts}W (was: {was})"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lce-boost-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn battery_at(soc: f64) -> State {
        let mut st = State::default();
        st.battery.modules = 3;
        st.battery.capacity_wh = 15000.0;
        st.battery.soc_percent = soc;
        st
    }

    #[test]
    fn runs_for_the_chosen_time_and_survives_a_restart() {
        let dir = temp_dir("run");
        let store = BoostStore::load(&dir);
        assert_eq!(store.active_until(1000), None);
        assert_eq!(store.start(15, 1000), Ok(1900));
        assert_eq!(BoostStore::load(&dir).active_until(1899), Some(1900));
        assert_eq!(store.active_until(1900), None);
        store.stop().unwrap();
        assert_eq!(BoostStore::load(&dir).active_until(1000), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_other_durations_and_a_clock_that_jumped() {
        let dir = temp_dir("refuse");
        let store = BoostStore::load(&dir);
        assert!(store.start(0, 1000).is_err());
        assert!(store.start(600, 1000).is_err());
        store.start(300, 100_000).unwrap();
        assert_eq!(store.active_until(50_000), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vendor_window_accepts_the_apps_48_hour_range_and_rejects_bad_ones() {
        let dir = temp_dir("window");
        let store = BoostStore::load(&dir);
        let now = 1_800_000_000;
        // The app's setEmergencyCharge uses now -> top of current hour + 48 h.
        let end = now - now % 3600 + 172_800;
        assert_eq!(store.start_window(now, end, now), Ok(end));
        assert_eq!(store.active_until(now), Some(end));
        assert_eq!(store.window(now), Some((now, end)));
        assert_eq!(BoostStore::load(&dir).active_until(now + 10), Some(end));

        // A start in the past (network delay) is clamped to now.
        store.start_window(now - 5, now + 900, now).unwrap();
        assert_eq!(store.window(now), Some((now, now + 900)));
        assert_eq!(store.active_until(now + 899), Some(now + 900));
        assert_eq!(store.active_until(now + 900), None);

        // Future window: stored/reported but not charging yet.
        store.start_window(now + 600, now + 1800, now).unwrap();
        assert_eq!(store.window(now), Some((now + 600, now + 1800)));
        assert_eq!(store.active_until(now + 599), None);
        assert_eq!(store.active_until(now + 600), Some(now + 1800));

        assert!(store.start_window(now, now + 900, now + 900).is_err());
        assert!(store.start_window(now, now, now).is_err());
        assert!(store
            .start_window(now, now + MAX_WINDOW_SECS + 1, now)
            .is_err());
        // Off is always safe.
        store.stop().unwrap();
        assert_eq!(store.window(now), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_until_only_file_still_works() {
        let dir = temp_dir("legacy");
        let until = 1_800_000_000u64 + 900;
        std::fs::write(dir.join(FILE_NAME), format!(r#"{{"until":{until}}}"#)).unwrap();
        let store = BoostStore::load(&dir);
        assert_eq!(store.window(until - 300), Some((until - 18_000, until)));
        assert_eq!(store.active_until(until - 300), Some(until));
        assert_eq!(store.active_until(until), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn charges_at_the_limit_until_the_maximum_level() {
        let mut policy = PolicyConfig {
            charge_limit_w: 10000,
            ..Default::default()
        };
        policy.optimizer.max_soc_percent = 95.0;
        assert_eq!(setpoint(&policy, &battery_at(40.0), "idle").0, 10000);
        assert_eq!(setpoint(&policy, &battery_at(95.0), "idle").0, 0);
        assert_eq!(setpoint(&policy, &State::default(), "idle").0, 0);
        policy.charge_limit_w = 0;
        // 0 = no limit: the most the hardware takes.
        assert_eq!(
            setpoint(&policy, &battery_at(40.0), "idle").0,
            crate::config::MAX_BATTERY_POWER_W
        );
    }
}

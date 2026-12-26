// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Everything the unit can tell about itself, for the Hardware tab. Strictly
// read-only: /proc, /sys and a few query commands.
//
// The report is a list of ready-formatted sections, so the page renders any of
// them the same way and a new reading needs no change there.

mod battery;
mod machine;
mod software;
mod source;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::telemetry::State;
pub use source::Source;

/// The span over which usage and throughput are measured.
const SAMPLE_SPAN: Duration = Duration::from_millis(500);
/// Software facts change rarely and cost process spawns to collect.
const INFO_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    pub sections: Vec<Section>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Section {
    pub title: String,
    pub meters: Vec<Meter>,
    pub rows: Vec<(String, String)>,
    pub table: Option<Table>,
    /// Long lists start folded.
    pub collapsed: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Meter {
    pub label: String,
    pub percent: f64,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Table {
    pub columns: Vec<&'static str>,
    pub rows: Vec<Vec<String>>,
}

impl Section {
    pub fn new(title: impl Into<String>) -> Section {
        Section {
            title: title.into(),
            ..Default::default()
        }
    }

    pub fn collapsed(mut self) -> Section {
        self.collapsed = true;
        self
    }

    /// Empty values are left out: not every unit has every reading.
    pub fn row(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() {
            self.rows.push((key.into(), value));
        }
    }

    pub fn meter(&mut self, label: impl Into<String>, percent: f64, text: impl Into<String>) {
        self.meters.push(Meter {
            label: label.into(),
            percent: percent.clamp(0.0, 100.0),
            text: text.into(),
        });
    }

    pub fn set_table(&mut self, columns: &[&'static str], rows: Vec<Vec<String>>) {
        if !rows.is_empty() {
            self.table = Some(Table {
                columns: columns.to_vec(),
                rows,
            });
        }
    }

    fn is_empty(&self) -> bool {
        self.meters.is_empty() && self.rows.is_empty() && self.table.is_none()
    }
}

fn report(sections: Vec<Section>) -> Report {
    Report {
        sections: sections.into_iter().filter(|s| !s.is_empty()).collect(),
    }
}

pub fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn duration(seconds: u64) -> String {
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    if days > 0 {
        format!("{days} d {hours} h {minutes} min")
    } else if hours > 0 {
        format!("{hours} h {minutes} min")
    } else {
        format!("{minutes} min {} s", seconds % 60)
    }
}

/// The readings that move: usage, temperatures, traffic and the battery.
pub fn live(state: &State, app_uptime: Duration) -> Report {
    let mut sections = machine::sections(&Source::system(), SAMPLE_SPAN);
    sections.extend(battery::sections(state, app_uptime));
    report(sections)
}

/// `live` without battery telemetry, for the developer-only bridge role.
#[cfg(feature = "bridge")]
pub fn live_machine() -> Report {
    report(machine::sections(&Source::system(), SAMPLE_SPAN))
}

/// Identity, software versions, devices and packages, cached for a while.
pub fn info() -> Report {
    static CACHE: Mutex<Option<(Instant, Report)>> = Mutex::new(None);
    // Held while collecting, so parallel requests do not all spawn commands.
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, cached)) = cache.as_ref() {
        if at.elapsed() < INFO_LIFETIME {
            return cached.clone();
        }
    }
    let fresh = report(software::sections(&Source::system()));
    *cache = Some((Instant::now(), fresh.clone()));
    fresh
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes_and_times() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(241_968 * 1024), "236.3 MiB");
        assert_eq!(duration(78_686), "21 h 51 min");
        assert_eq!(duration(90_061), "1 d 1 h 1 min");
        assert_eq!(percent(1, 0), 0.0);
    }

    #[test]
    fn empty_sections_and_values_are_left_out() {
        let mut kept = Section::new("kept");
        kept.row("a", "1");
        kept.row("b", "");
        let out = report(vec![Section::new("empty"), kept]);
        assert_eq!(out.sections.len(), 1);
        assert_eq!(
            out.sections[0].rows,
            vec![("a".to_string(), "1".to_string())]
        );
    }
}

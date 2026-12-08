// SPDX-License-Identifier: GPL-3.0-only
//
// The power hardware, from the telemetry the driver already collects. Nothing
// extra is asked of the buses.

use std::time::Duration;

use super::{duration, Section};
use crate::telemetry::{now_unix, State};

pub fn sections(state: &State, app_uptime: Duration) -> Vec<Section> {
    let mut app = Section::new("This program");
    app.row("Running for", duration(app_uptime.as_secs()));
    app.row("Active faults", state.faults.join(", "));
    vec![
        app,
        bank(state),
        packs(state),
        inverters(state),
        controller(state),
        grid_and_can(state),
    ]
}

fn bank(state: &State) -> Section {
    let b = &state.battery;
    let mut s = Section::new("Battery bank");
    if b.modules == 0 && b.capacity_wh == 0.0 {
        return s;
    }
    s.meter(
        "State of charge",
        b.soc_percent,
        format!("{:.0} %", b.soc_percent),
    );
    if b.soh_percent > 0.0 {
        s.meter(
            "State of health",
            b.soh_percent,
            format!("{:.0} %", b.soh_percent),
        );
    }
    s.row("Modules", b.modules.to_string());
    s.row("Capacity", format!("{:.2} kWh", b.capacity_wh / 1000.0));
    s.row("Remaining", format!("{:.2} kWh", b.remaining_wh / 1000.0));
    s.row("Voltage", format!("{:.1} V", b.voltage_v));
    s.row("Current", format!("{:.1} A", b.current_a));
    s.row("Power (+ = charging)", format!("{:.0} W", b.power_w));
    s.row("Temperature", format!("{:.1} °C", b.temp_c));
    s.row("Charge cycles", b.cycle_count.to_string());
    s.row(
        "Charging blocked",
        if b.charge_blocked { "yes" } else { "no" },
    );
    s
}

fn packs(state: &State) -> Section {
    let mut s = Section::new("Battery packs");
    let now = now_unix();
    let rows = state
        .can
        .batteries
        .iter()
        .map(|p| {
            vec![
                format!("{}.{}", p.cabinet, p.position),
                format!("{} %", p.soc_percent),
                format!("{} %", p.health_percent),
                format!("{:.2} V", f64::from(p.voltage_mv) / 1000.0),
                format!("{:.1} A", f64::from(p.current_ma) / 1000.0),
                p.cell_count.to_string(),
                format!(
                    "{}–{} mV (avg {})",
                    p.cell_min_mv, p.cell_max_mv, p.cell_avg_mv
                ),
                format!("{:.0}–{:.0} °C", p.temp_min_c, p.temp_max_c),
                p.discharges.to_string(),
                if p.charge_mos_open { "open" } else { "closed" }.to_string(),
                format!("{} s ago", now.saturating_sub(p.last_seen)),
            ]
        })
        .collect();
    s.set_table(
        &[
            "Pack",
            "Charge",
            "Health",
            "Voltage",
            "Current",
            "Cells",
            "Cell voltage",
            "Temperature",
            "Cycles",
            "Charge MOS",
            "Seen",
        ],
        rows,
    );
    s
}

fn inverters(state: &State) -> Section {
    let mut s = Section::new("Inverters");
    let rows = state
        .inverters
        .iter()
        .map(|i| {
            vec![
                i.index.to_string(),
                if i.running { "yes" } else { "no" }.to_string(),
                i.mode.clone(),
                format!("{:.0} W", i.power_w),
                format!("{:.2} Hz", i.frequency_hz),
                format!("{:.0} °C", i.dc_temp_c),
                i.faults.join(", "),
            ]
        })
        .collect();
    s.set_table(
        &[
            "#",
            "Running",
            "Mode",
            "Power",
            "Frequency",
            "DC temperature",
            "Faults",
        ],
        rows,
    );
    s
}

/// The housekeeping microcontroller. Its values are shown as the vendor
/// driver gives them.
fn controller(state: &State) -> Section {
    let mcu = &state.mcu;
    let mut s = Section::new("Housekeeping controller (MCU)");
    if !mcu.present {
        return s;
    }
    for (key, value) in &mcu.extra {
        // The vendor driver's marker for a sensor that is not fitted.
        if value != "-999.00" {
            s.row(key.replace('_', " "), value.clone());
        }
    }
    s.row("status", mcu.mcu_status.clone());
    s.row("con power", mcu.con_power.clone());
    for (index, value) in mcu.inverter.iter().enumerate() {
        s.row(format!("inverter {index}"), value.clone());
    }
    s
}

fn grid_and_can(state: &State) -> Section {
    let mut s = Section::new("Grid meter and CAN bus");
    let m = &state.meter;
    if m.freq_hz > 0.0 {
        s.row("Grid frequency", format!("{:.2} Hz", m.freq_hz));
        let per_phase = |values: [f64; 3]| values.map(|v| format!("{v:.1} A")).join(" / ");
        let volts = m.voltage_v.map(|v| format!("{v:.0} V")).join(" / ");
        s.row("Voltage L1 / L2 / L3", volts);
        s.row("Current L1 / L2 / L3", per_phase(m.current_a));
        s.row(
            "Power L1 / L2 / L3",
            m.power_w.map(|v| format!("{v} W")).join(" / "),
        );
    }
    if state.can.enabled {
        s.row("CAN interface", state.can.iface.clone());
        s.row("CAN frames", state.can.frames.to_string());
        s.row("CAN messages", state.can.messages.to_string());
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_hardware_gives_empty_sections() {
        let all = sections(&State::default(), Duration::from_secs(5));
        assert!(all.iter().skip(1).all(|s| s.is_empty()));
    }
}

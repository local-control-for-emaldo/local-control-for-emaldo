// SPDX-License-Identifier: GPL-3.0-only
//
// The realtime power figures for the sign-in page. This is the one reading
// available without a login, so it holds only what the flow diagram draws.

use crate::config::Config;
use crate::telemetry::State;

/// None unless the server is closed to everything outside the LAN: these
/// figures show when a home is in use. Also none before a password is set.
pub fn live_json(cfg: &Config, st: &State) -> Option<serde_json::Value> {
    if !cfg.web.lan_only || cfg.admin.password_hash.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "pv_w": st.pv.power_w,
        "grid_w": st.grid.net_w,
        "grid_phase_w": grid_phase_w(st),
        "grid_phase_a": grid_phase_a(st),
        "battery_w": st.battery.power_w,
        "load_w": st.load.net_w,
        "soc_percent": st.battery.soc_percent,
        "updated_at": st.updated_at,
    }))
}

/// Per-phase grid power (+ import) from the grid meter. Only the meter measures
/// phases; the other flows have no per-phase reading, so they are not sent.
/// None while the meter is absent, so the page hides the phase figures.
fn grid_phase_w(st: &State) -> Option<[i32; 3]> {
    st.meter.available.then_some(st.meter.power_w)
}

/// Per-phase current as the meter measures it, A (apparent: it includes the
/// reactive current that the active power alone does not show). None while the
/// meter is absent.
fn grid_phase_a(st: &State) -> Option<[f64; 3]> {
    st.meter
        .available
        .then(|| st.meter.current_a.map(|a| (a * 100.0).round() / 100.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed_up() -> Config {
        let mut cfg = Config::default();
        cfg.admin.password_hash = "set".into();
        cfg.web.lan_only = true;
        cfg
    }

    #[test]
    fn gives_only_the_flow_figures() {
        let reply = live_json(&signed_up(), &State::default()).unwrap();
        let mut keys: Vec<_> = reply.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["battery_w", "grid_phase_a", "grid_phase_w", "grid_w", "load_w", "pv_w", "soc_percent", "updated_at"]
        );
    }

    #[test]
    fn grid_phases_only_when_the_meter_is_there() {
        let mut st = State::default();
        let reply = live_json(&signed_up(), &st).unwrap();
        assert!(reply["grid_phase_w"].is_null());

        st.meter.available = true;
        st.meter.power_w = [1200, -300, 50];
        let reply = live_json(&signed_up(), &st).unwrap();
        assert_eq!(reply["grid_phase_w"], serde_json::json!([1200, -300, 50]));
    }

    #[test]
    fn closed_without_the_lan_boundary_or_a_password() {
        let mut open = signed_up();
        open.web.lan_only = false;
        assert!(live_json(&open, &State::default()).is_none());
        assert!(live_json(&Config::default(), &State::default()).is_none());
    }
}

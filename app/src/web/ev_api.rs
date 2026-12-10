// SPDX-License-Identifier: GPL-3.0-only
//
// Web endpoints for the car charger: its status, the pause/resume control and
// the charging settings. The charge point's password is never sent back.

use std::io::Write;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{respond_json, WebServer};
use crate::config::EvChargerConfig;
use crate::ev_control::{Priority, MAX_CURRENT_A, MIN_CURRENT_A};
use crate::ev_driver::EvHub;
use crate::ocpp_server;

type Outcome = Result<Value, (u16, String)>;

fn bad_request(message: impl Into<String>) -> (u16, String) {
    (400, message.into())
}

impl WebServer {
    /// Install the car charger's control once the driver has started it.
    pub fn set_ev(&self, hub: Arc<EvHub>) {
        let _ = self.ev.set(hub);
    }

    /// Handle `GET` or `POST /api/v1/ev`. The caller has checked the session.
    pub(super) fn ev_api(&self, stream: &mut impl Write, method: &str, body: &[u8]) {
        let outcome = match method {
            "GET" => Ok(self.ev_view()),
            "POST" => self.ev_change(body),
            _ => Err((405, "method not allowed".into())),
        };
        let _ = match outcome {
            Ok(value) => respond_json(stream, 200, &value),
            Err((status, error)) => respond_json(stream, status, &json!({ "error": error })),
        };
    }

    fn ev_view(&self) -> Value {
        let config = self.cfg.get();
        let ev = &config.policy.ev;
        let hub = self.ev.get();
        let status = hub.map(|h| h.status()).unwrap_or_default();
        let (connected, charge_point, vehicle) = match hub {
            Some(h) => {
                let link = ocpp_server::lock(&h.link);
                let point = link.point();
                (
                    link.connected(),
                    json!({
                        "vendor": point.vendor,
                        "model": point.model,
                        "connector_status": point.connector_status,
                        "charging": point.transaction_id.is_some(),
                    }),
                    json!({
                        "power_w": point.meter.power_w,
                        "energy_kwh": point.meter.energy_kwh,
                        "current_a": point.meter.current_offered_a,
                        "phase_a": point.meter.current_a,
                    }),
                )
            }
            None => (false, json!({}), json!({})),
        };
        json!({
            "enabled": ev.enabled,
            "paused": ev.paused,
            "max_current_a": ev.max_current_a,
            "phases": ev.phases,
            "priority": ev.priority,
            "charge_from_battery_discharge": ev.charge_from_battery_discharge,
            "ocpp_port": ev.ocpp_port,
            "password_set": !ev.ocpp_password.is_empty(),
            "listening_port": hub.map_or(0, |h| h.listen_port),
            // Only an enabled charger that is not listening on its port needs a restart.
            "restart_needed": ev.enabled && hub.is_some_and(|h| h.listen_port != ev.ocpp_port),
            "fuse": {
                "enabled": config.policy.fuse_guard.enabled,
                "limit_a": config.policy.fuse_guard.limit_a(),
            },
            "limits": { "min_current_a": MIN_CURRENT_A, "max_current_a": MAX_CURRENT_A },
            "connected": connected,
            "charge_point": charge_point,
            "vehicle": vehicle,
            "status": status,
        })
    }

    /// `{"action":"pause"}` / `{"action":"resume"}`, or `{"settings":{...}}` with any of
    /// `enabled`, `max_current_a`, `phases`, `priority`, `charge_from_battery_discharge`.
    fn ev_change(&self, body: &[u8]) -> Outcome {
        let request: Value = serde_json::from_slice(body).map_err(|e| bad_request(format!("bad request: {e}")))?;
        if let Some(action) = request["action"].as_str() {
            return match action {
                "pause" => {
                    self.telem.add_event("warn", "ev", "charging paused from the web");
                    self.ev_update(|ev| ev.paused = true)
                }
                "resume" => {
                    self.telem.add_event("info", "ev", "charging resumed from the web");
                    self.ev_update(|ev| ev.paused = false)
                }
                other => Err(bad_request(format!("unknown action {other}"))),
            };
        }
        let settings = request.get("settings").cloned().unwrap_or(request);
        let parsed = parse_settings(&settings)?;
        self.ev_update(|ev| parsed.apply(ev))
    }

    /// Change the charger settings and save the whole document. Refuses nothing
    /// the parsing did not already accept.
    fn ev_update(&self, change: impl FnOnce(&mut EvChargerConfig)) -> Outcome {
        let mut config = self.cfg.get();
        change(&mut config.policy.ev);
        config.policy.clamp_power_limits();
        self.cfg.save(&config).map_err(|e| (500, e))?;
        Ok(self.ev_view())
    }
}

/// Settings from a request. Each field is optional; absent ones are kept.
#[derive(Debug, Default, PartialEq)]
struct Settings {
    enabled: Option<bool>,
    max_current_a: Option<u32>,
    phases: Option<u32>,
    priority: Option<Priority>,
    charge_from_battery_discharge: Option<bool>,
    ocpp_port: Option<u16>,
    /// Some("") clears the password; the masked placeholder keeps the stored one.
    ocpp_password: Option<String>,
}

impl Settings {
    fn apply(&self, ev: &mut EvChargerConfig) {
        if let Some(v) = self.enabled {
            ev.enabled = v;
        }
        if let Some(v) = self.ocpp_port {
            ev.ocpp_port = v;
        }
        if let Some(v) = &self.ocpp_password {
            if v != MASKED_PASSWORD {
                ev.ocpp_password = v.clone();
            }
        }
        if let Some(v) = self.max_current_a {
            ev.max_current_a = v;
        }
        if let Some(v) = self.phases {
            ev.phases = v;
        }
        if let Some(v) = self.priority {
            ev.priority = v;
        }
        if let Some(v) = self.charge_from_battery_discharge {
            ev.charge_from_battery_discharge = v;
        }
    }
}

/// Shown in place of the stored password; sending it back keeps the stored one.
const MASKED_PASSWORD: &str = "********";

/// Reject out-of-range values with a message, rather than quietly changing them.
fn parse_settings(v: &Value) -> Result<Settings, (u16, String)> {
    let mut s = Settings::default();
    if let Some(n) = v.get("ocpp_port") {
        match n.as_u64().and_then(|p| u16::try_from(p).ok()) {
            Some(p) if crate::config::EV_PORT_RANGE.contains(&p) => s.ocpp_port = Some(p),
            _ => return Err(bad_request("ocpp_port must be 1024 to 65535")),
        }
    }
    if let Some(p) = v.get("ocpp_password") {
        s.ocpp_password = Some(
            p.as_str()
                .ok_or_else(|| bad_request("ocpp_password must be text"))?
                .to_string(),
        );
    }
    if let Some(b) = v.get("enabled") {
        s.enabled = Some(b.as_bool().ok_or_else(|| bad_request("enabled must be true or false"))?);
    }
    if let Some(n) = v.get("max_current_a") {
        let a = n.as_u64().ok_or_else(|| bad_request("max_current_a must be a whole number"))?;
        if !(u64::from(MIN_CURRENT_A)..=u64::from(MAX_CURRENT_A)).contains(&a) {
            return Err(bad_request(format!("max_current_a must be {MIN_CURRENT_A} to {MAX_CURRENT_A} A")));
        }
        s.max_current_a = Some(a as u32);
    }
    if let Some(n) = v.get("phases") {
        match n.as_u64() {
            Some(p @ (1 | 3)) => s.phases = Some(p as u32),
            _ => return Err(bad_request("phases must be 1 or 3")),
        }
    }
    if let Some(p) = v.get("priority") {
        s.priority = Some(match p.as_str() {
            Some("battery") => Priority::Battery,
            Some("ev") => Priority::Ev,
            _ => return Err(bad_request("priority must be \"battery\" or \"ev\"")),
        });
    }
    if let Some(b) = v.get("charge_from_battery_discharge") {
        s.charge_from_battery_discharge = Some(
            b.as_bool()
                .ok_or_else(|| bad_request("charge_from_battery_discharge must be true or false"))?,
        );
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_checked_not_clamped() {
        assert!(parse_settings(&json!({ "max_current_a": 5 })).is_err());
        assert!(parse_settings(&json!({ "max_current_a": 33 })).is_err());
        assert!(parse_settings(&json!({ "phases": 2 })).is_err());
        assert!(parse_settings(&json!({ "priority": "sun" })).is_err());
        assert!(parse_settings(&json!({ "enabled": "yes" })).is_err());
        let ok = parse_settings(&json!({ "max_current_a": 10, "phases": 1, "priority": "ev" })).unwrap();
        assert_eq!(ok.max_current_a, Some(10));
        assert_eq!(ok.phases, Some(1));
        assert_eq!(ok.priority, Some(Priority::Ev));
    }

    #[test]
    fn the_masked_password_keeps_the_stored_one() {
        let mut ev = EvChargerConfig { ocpp_password: "old".into(), ..EvChargerConfig::default() };
        parse_settings(&json!({ "ocpp_password": "********" })).unwrap().apply(&mut ev);
        assert_eq!(ev.ocpp_password, "old");
        parse_settings(&json!({ "ocpp_password": "new" })).unwrap().apply(&mut ev);
        assert_eq!(ev.ocpp_password, "new");
        assert!(parse_settings(&json!({ "ocpp_port": 80 })).is_err(), "privileged ports refused");
    }

    #[test]
    fn absent_fields_keep_their_value() {
        let mut ev = EvChargerConfig { max_current_a: 12, ..EvChargerConfig::default() };
        parse_settings(&json!({ "enabled": true })).unwrap().apply(&mut ev);
        assert!(ev.enabled);
        assert_eq!(ev.max_current_a, 12);
        assert!(!ev.charge_from_battery_discharge, "default is unchecked");
    }
}

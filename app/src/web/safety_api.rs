// SPDX-License-Identifier: GPL-3.0-only
//
// Web endpoints for the hard limits and the software update. Both can change
// how the hardware is protected, so every change asks for the admin password
// again on top of the login session.

use std::io::Write;
use std::time::Duration;

use serde_json::{json, Value};

use super::{respond_json, WebServer};
use crate::hardlimits::HardLimits;

/// Slows down guessing the password through these endpoints.
const WRONG_PASSWORD_DELAY: Duration = Duration::from_secs(2);

type Outcome = Result<Value, (u16, String)>;

fn bad_request(message: impl Into<String>) -> (u16, String) {
    (400, message.into())
}

impl WebServer {
    /// Handle a `/api/v1/hardlimits...` or `/api/v1/update...` request. The
    /// caller has already checked the session.
    pub(super) fn safety_api(&self, stream: &mut impl Write, method: &str, route: &str, body: &[u8]) {
        let request: Value = serde_json::from_slice(body).unwrap_or_default();
        let outcome = match (method, route) {
            ("GET", "/api/v1/hardlimits") => Ok(self.limits_view()),
            ("POST", "/api/v1/hardlimits/propose") => self.propose_limits(&request),
            ("POST", "/api/v1/hardlimits/confirm") => self.confirm_limits(&request),
            ("GET", "/api/v1/update") => Ok(json!(self.updater.status())),
            ("POST", "/api/v1/update/check") => Ok(json!(self.updater.check())),
            ("POST", "/api/v1/update/token") => self.set_update_token(&request),
            ("POST", "/api/v1/update/install") => self.install_update(&request),
            _ => Err((404, "not found".into())),
        };
        let _ = match outcome {
            Ok(value) => respond_json(stream, 200, &value),
            Err((status, error)) => respond_json(stream, status, &json!({ "error": error })),
        };
    }

    fn require_password(&self, request: &Value) -> Result<(), (u16, String)> {
        if self.check_password(request["password"].as_str().unwrap_or("")) {
            return Ok(());
        }
        std::thread::sleep(WRONG_PASSWORD_DELAY);
        self.telem.add_event("warn", "auth", "wrong password for a protected change");
        // Not 401: the page treats that as an expired session.
        Err((403, "wrong password".into()))
    }

    fn limits_view(&self) -> Value {
        let store = self.cfg.limits();
        json!({ "limits": store.current(), "fault": store.fault() })
    }

    fn propose_limits(&self, request: &Value) -> Outcome {
        self.require_password(request)?;
        let wanted: HardLimits = serde_json::from_value(request["limits"].clone())
            .map_err(|e| bad_request(format!("bad limits: {e}")))?;
        let current = self.cfg.limits().current();
        let code = self.cfg.limits().propose(wanted).map_err(bad_request)?;
        Ok(json!({ "code": code, "current": current, "proposed": wanted }))
    }

    fn confirm_limits(&self, request: &Value) -> Outcome {
        self.require_password(request)?;
        let before = self.cfg.limits().current();
        let after = self
            .cfg
            .limits()
            .confirm(request["code"].as_str().unwrap_or(""))
            .map_err(bad_request)?;
        self.telem.add_event("warn", "limits", format!("hard limits changed from {before:?} to {after:?}"));
        Ok(self.limits_view())
    }

    fn set_update_token(&self, request: &Value) -> Outcome {
        self.require_password(request)?;
        self.updater
            .set_token(request["token"].as_str().unwrap_or("").trim())
            .map_err(bad_request)?;
        self.telem.add_event("info", "update", "GitHub token changed");
        Ok(json!(self.updater.status()))
    }

    fn install_update(&self, request: &Value) -> Outcome {
        self.require_password(request)?;
        let version = request["version"].as_str().unwrap_or("");
        let message = self.updater.install(version).map_err(|e| {
            self.telem.add_event("warn", "update", format!("update to {version} failed: {e}"));
            bad_request(e)
        })?;
        self.telem.add_event("warn", "update", message.clone());
        Ok(json!({ "ok": true, "message": message }))
    }
}

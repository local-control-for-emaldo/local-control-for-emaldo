// SPDX-License-Identifier: GPL-3.0-only
//
// Signing in, passwords and account management.

use std::collections::HashMap;
use std::io::Write;
use std::time::Duration;

use serde_json::{json, Value};

use super::{auth, respond_json, WebServer};
use crate::accounts::{self, Access, BUILTIN_ADMIN};
use crate::util;

/// Slows down password guessing.
pub(super) const WRONG_PASSWORD_DELAY: Duration = Duration::from_secs(2);

/// Who is making a request.
pub(super) struct User {
    pub name: String,
    pub access: Access,
}

type Outcome = Result<Value, (u16, String)>;

fn bad_request(message: impl Into<String>) -> (u16, String) {
    (400, message.into())
}

fn text<'a>(request: &'a Value, key: &str) -> &'a str {
    request[key].as_str().unwrap_or("")
}

impl WebServer {
    pub(super) fn current_user(&self, headers: &HashMap<String, String>) -> Option<User> {
        // Before first-run setup nobody is signed in, whatever they hold.
        if self.cfg.get().admin.password_hash.is_empty() {
            return None;
        }
        let name = self.sessions.user_of(&auth::token_of(headers)?)?;
        let access = if name == BUILTIN_ADMIN {
            Access::Admin
        } else {
            self.accounts.access_of(&name)?
        };
        Some(User { name, access })
    }

    /// The access level of `name` if `password` is right.
    pub(super) fn verify_password(&self, name: &str, password: &str) -> Option<Access> {
        if name != BUILTIN_ADMIN {
            return self.accounts.verify(name, password);
        }
        let admin = self.cfg.get().admin;
        (!admin.password_hash.is_empty()
            && util::hash_password(password, &admin.password_salt) == admin.password_hash)
            .then_some(Access::Admin)
    }

    pub(super) fn handle_login(&self, stream: &mut impl Write, body: &[u8], secure: bool) {
        let Ok(request) = serde_json::from_slice::<Value>(body) else {
            let _ = respond_json(stream, 400, &json!({"error": "bad json"}));
            return;
        };
        // No name means the built-in account, as before there were others.
        let name = match accounts::normalize_name(text(&request, "user")) {
            n if n.is_empty() => BUILTIN_ADMIN.to_string(),
            n => n,
        };
        let set_up = !self.cfg.get().admin.password_hash.is_empty();
        if !set_up
            || self
                .verify_password(&name, text(&request, "password"))
                .is_none()
        {
            std::thread::sleep(WRONG_PASSWORD_DELAY);
            self.telem.add_event("warn", "auth", "failed login");
            let _ = respond_json(
                stream,
                401,
                &json!({"error": "unknown user or wrong password"}),
            );
            return;
        }
        let token = self.sessions.issue(&name);
        self.telem
            .add_event("info", "auth", format!("login: {name}"));
        let body = json!({ "token": token }).to_string();
        let secure = if secure { "; Secure" } else { "" };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: {}{token}; Path=/; HttpOnly; SameSite=Strict{secure}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            auth::COOKIE_NAME,
            body.len(),
        );
        let _ = stream.write_all(response.as_bytes());
    }

    /// Drop the caller's session (best effort; returns 200 regardless).
    pub(super) fn handle_logout(
        &self,
        stream: &mut impl Write,
        headers: &HashMap<String, String>,
        secure: bool,
    ) {
        if let Some(token) = auth::token_of(headers) {
            self.sessions.remove(&token);
        }
        let secure = if secure { "; Secure" } else { "" };
        let body = r#"{"ok":true}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nSet-Cookie: {}; Path=/; Max-Age=0; HttpOnly; SameSite=Strict{secure}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            auth::COOKIE_NAME,
            body.len(),
        );
        let _ = stream.write_all(response.as_bytes());
    }

    /// Change the caller's own password.
    pub(super) fn handle_password(
        &self,
        stream: &mut impl Write,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) {
        let Some(user) = self.current_user(headers) else {
            return;
        };
        let request: Value = serde_json::from_slice(body).unwrap_or_default();
        let outcome = self.change_own_password(&user, &request).map(|()| {
            // Anyone else holding the old password is signed out.
            self.sessions
                .remove_user(&user.name, auth::token_of(headers).as_deref());
            self.telem.add_event(
                "warn",
                "auth",
                format!("password changed for {}", user.name),
            );
            json!({"ok": true})
        });
        reply(stream, outcome);
    }

    fn change_own_password(&self, user: &User, request: &Value) -> Result<(), (u16, String)> {
        // Not 401: the page treats that as an expired session.
        self.require_password(&user.name, text(request, "current"))?;
        let fresh = text(request, "new");
        if user.name != BUILTIN_ADMIN {
            return self
                .accounts
                .set_password(&user.name, fresh)
                .map_err(bad_request);
        }
        accounts::check_password_length(fresh).map_err(bad_request)?;
        let mut cfg = self.cfg.get();
        cfg.admin.password_salt = util::new_salt();
        cfg.admin.password_hash = util::hash_password(fresh, &cfg.admin.password_salt);
        self.cfg
            .save(&cfg)
            .map_err(|e| (500, format!("save failed: {e}")))
    }

    /// Ask for the password again before a change that a borrowed browser
    /// session must not be able to make.
    pub(super) fn require_password(&self, name: &str, password: &str) -> Result<(), (u16, String)> {
        if self.verify_password(name, password).is_some() {
            return Ok(());
        }
        std::thread::sleep(WRONG_PASSWORD_DELAY);
        self.telem
            .add_event("warn", "auth", "wrong password for a protected change");
        Err((403, "wrong password".into()))
    }

    /// `GET`/`POST /api/v1/users`. The caller has checked for admin access.
    pub(super) fn users_api(
        &self,
        stream: &mut impl Write,
        user: &User,
        method: &str,
        body: &[u8],
    ) {
        let outcome = if method == "POST" {
            let request: Value = serde_json::from_slice(body).unwrap_or_default();
            self.change_users(user, &request)
                .map(|()| self.users_view())
        } else {
            Ok(self.users_view())
        };
        reply(stream, outcome);
    }

    fn users_view(&self) -> Value {
        let extra = self.accounts.list().into_iter();
        let users: Vec<Value> = std::iter::once((BUILTIN_ADMIN.to_string(), Access::Admin))
            .chain(extra)
            .map(|(name, access)| {
                json!({ "name": name, "access": access, "builtin": name == BUILTIN_ADMIN })
            })
            .collect();
        json!({ "users": users, "fault": self.accounts.fault() })
    }

    fn change_users(&self, user: &User, request: &Value) -> Result<(), (u16, String)> {
        self.require_password(&user.name, text(request, "admin_password"))?;
        let name = accounts::normalize_name(text(request, "name"));
        if name == BUILTIN_ADMIN {
            return Err(bad_request("the built-in account cannot be changed here"));
        }
        let access = || -> Result<Access, (u16, String)> {
            serde_json::from_value(request["access"].clone())
                .map_err(|_| bad_request("access must be \"admin\" or \"viewer\""))
        };
        let action = text(request, "action");
        match action {
            "create" => self
                .accounts
                .create(&name, access()?, text(request, "password")),
            "set_access" => self.accounts.set_access(&name, access()?),
            "set_password" => self.accounts.set_password(&name, text(request, "password")),
            "delete" => self.accounts.delete(&name),
            _ => return Err(bad_request("unknown action")),
        }
        .map_err(bad_request)?;
        if matches!(action, "set_password" | "delete") {
            self.sessions.remove_user(&name, None);
        }
        self.telem.add_event(
            "warn",
            "auth",
            format!("user {name}: {action} by {}", user.name),
        );
        Ok(())
    }
}

fn reply(stream: &mut impl Write, outcome: Outcome) {
    let _ = match outcome {
        Ok(value) => respond_json(stream, 200, &value),
        Err((status, error)) => respond_json(stream, status, &json!({ "error": error })),
    };
}

#[cfg(test)]
#[path = "accounts_api_tests.rs"]
mod tests;

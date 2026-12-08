// SPDX-License-Identifier: GPL-3.0-only
//
// Whole requests through the server, so the access gate is tested where it
// sits and not only as a function.

use std::io::{Cursor, Read, Write};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::web::WebServer;

const ADMIN_PW: &str = "admin-password";
const GUEST_PW: &str = "guest-password";

/// A request to read from and a response written back.
struct Exchange {
    request: Cursor<Vec<u8>>,
    response: Vec<u8>,
}

impl Read for Exchange {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.request.read(buf)
    }
}

impl Write for Exchange {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.response.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn server(tag: &str) -> Arc<WebServer> {
    let dir = std::env::temp_dir().join(format!("lce-web-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
    let mut c = cfg.get();
    c.admin.password_salt = crate::util::new_salt();
    c.admin.password_hash = crate::util::hash_password(ADMIN_PW, &c.admin.password_salt);
    cfg.save(&c).unwrap();
    WebServer::new(cfg, crate::telemetry::Store::new(), None)
}

fn send(server: &WebServer, method: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut exchange = Exchange {
        request: Cursor::new(request.into_bytes()),
        response: Vec::new(),
    };
    server.serve(&mut exchange, false);
    let response = String::from_utf8_lossy(&exchange.response).into_owned();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let json = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("");
    (status, serde_json::from_str(json).unwrap_or(Value::Null))
}

fn login(server: &WebServer, user: &str, password: &str) -> String {
    let (status, reply) = send(
        server,
        "POST",
        "/api/v1/login",
        "",
        json!({"user": user, "password": password}),
    );
    assert_eq!(status, 200, "{reply}");
    reply["token"].as_str().unwrap().to_string()
}

fn create_guest(server: &WebServer, admin: &str, access: &str) -> (u16, Value) {
    let request = json!({
        "action": "create", "name": "guest", "access": access,
        "password": GUEST_PW, "admin_password": ADMIN_PW,
    });
    send(server, "POST", "/api/v1/users", admin, request)
}

#[test]
fn a_viewer_can_look_but_not_change() {
    let server = server("viewer");
    let admin = login(&server, "", ADMIN_PW);
    assert_eq!(create_guest(&server, &admin, "viewer").0, 200);
    let guest = login(&server, "Guest", GUEST_PW);

    assert_eq!(
        send(&server, "GET", "/api/v1/status", &guest, Value::Null).0,
        200
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/config", &guest, Value::Null).0,
        200
    );
    let (_, role) = send(&server, "GET", "/api/v1/role", &guest, Value::Null);
    assert_eq!(
        (role["user"].as_str(), role["access"].as_str()),
        (Some("guest"), Some("viewer"))
    );

    let before = server.cfg.get().policy.reserve_percent;
    let change = json!({"policy.reserve_percent": before + 7.0});
    for (path, body) in [
        ("/api/v1/config", change),
        ("/api/v1/schedule", json!({"enable": 0})),
        ("/api/v1/boost", json!({"minutes": 0})),
        ("/api/v1/cmd", json!({"cmd": "walk"})),
        ("/api/v1/role", json!({"role": "bridge"})),
        (
            "/api/v1/users",
            json!({"action": "delete", "name": "guest"}),
        ),
        ("/api/v1/update/install", json!({})),
    ] {
        assert_eq!(send(&server, "POST", path, &guest, body).0, 403, "{path}");
    }
    assert_eq!(
        send(&server, "GET", "/api/v1/users", &guest, Value::Null).0,
        403
    );
    assert_eq!(server.cfg.get().policy.reserve_percent, before);
}

#[test]
fn removing_or_demoting_a_user_takes_effect_at_once() {
    let server = server("revoke");
    let admin = login(&server, "admin", ADMIN_PW);
    create_guest(&server, &admin, "admin");
    let guest = login(&server, "guest", GUEST_PW);
    assert_eq!(
        send(&server, "GET", "/api/v1/users", &guest, Value::Null).0,
        200
    );

    let change = |action: &str| json!({"action": action, "name": "guest", "access": "viewer", "admin_password": ADMIN_PW});
    assert_eq!(
        send(
            &server,
            "POST",
            "/api/v1/users",
            &admin,
            change("set_access")
        )
        .0,
        200
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/users", &guest, Value::Null).0,
        403
    );
    assert_eq!(
        send(&server, "POST", "/api/v1/users", &admin, change("delete")).0,
        200
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/status", &guest, Value::Null).0,
        401
    );
}

#[test]
fn account_changes_need_the_password_again_and_spare_the_builtin_admin() {
    let server = server("guard");
    let admin = login(&server, "admin", ADMIN_PW);
    let no_password =
        json!({"action": "create", "name": "x", "access": "viewer", "password": GUEST_PW});
    assert_eq!(
        send(&server, "POST", "/api/v1/users", &admin, no_password).0,
        403
    );
    let delete_admin = json!({"action": "delete", "name": "admin", "admin_password": ADMIN_PW});
    assert_eq!(
        send(&server, "POST", "/api/v1/users", &admin, delete_admin).0,
        400
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/users", "", Value::Null).0,
        401
    );
}

#[test]
fn everyone_changes_their_own_password_only() {
    let server = server("password");
    let admin = login(&server, "admin", ADMIN_PW);
    create_guest(&server, &admin, "viewer");
    let guest = login(&server, "guest", GUEST_PW);
    let change = json!({"current": GUEST_PW, "new": "another-password"});
    assert_eq!(
        send(&server, "POST", "/api/v1/password", &guest, change).0,
        200
    );
    login(&server, "guest", "another-password");
    login(&server, "admin", ADMIN_PW);
}

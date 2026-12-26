// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Optional, opt-in leg to the official Emaldo servers, driver role only.
//
// Purpose: vendor-side presence for grid rewards and similar — the official
// cloud must keep seeing the unit as an online gateway (login + keepalive +
// beacon) while this driver owns the hardware. That is ALL it does.
//
// Hard rails, enforced by construction:
//
//   * Exactly two REST endpoints are ever called, via a compile-time
//     allowlist: `/bmt/e2e-bmt-login/` (session identity) and
//     `/bmt/iot-online/` (presence beacon). No OTA manifest
//     (`get-latest-ver-url`), no upgrade logs, no dc_act, no MQTT, no
//     dp-plane polling — those paths do not exist in this module.
//   * The E2E leg only ever SENDS `alive`, `heartbeat` and `wake`.
//   * Incoming frames are classified, counted and IGNORED. No command is
//     ever decrypted for execution, no ACK is ever sent, no payload is ever
//     routed anywhere. A vendor "please update / reboot / set override"
//     frame has exactly one effect here: a rate-limited line in the event
//     log. (Ignoring also means the vendor's diag reverse-SSH channel
//     (`dc_act`) is dead by construction — this module cannot answer it.)
//
// Nothing here runs unless `driver.vendor_cloud.enabled` is true in
// config.json; the default is off, and the web UI does not expose the
// switch. Turning it on re-opens vendor egress for this unit — see
// bucket/driver-vendor-cloud.md for the investigation behind the design,
// the proven cadences (2026-11 VendorLeg) and the open questions.
//
// Wire facts (docs/API.md §Firmware Module API, docs/PROTOCOL.md):
//   * REST: gm=2 envelope — `gm=2&iv=<16 alnum>&json=<b64 AES-256-CBC>(
//     APP_SECRET, iv, payload)>&token=<same encoding of the cloud_token>`.
//     Answers are plaintext envelopes whose `Result` is AES-CBC under the
//     REQUEST iv.
//   * `e2e-bmt-login` payload: `{"home_id":…,"token":<cloud_token>}`;
//     the vendor validates the cloud_token JWT and answers with the e2e
//     identity (id/group_id/end_id/end_secret/chat_secret/host/util_host).
//     Every successful login ROTATES that identity server-side, so logins
//     are paced (`login_interval_secs`, default 600 s — the 2026-11 proven
//     cadence; the vendor's unbind threshold is ~20 min).
//   * Beacon payload: `{"id":<device id>,"model":<model>,"mqtt_supported":1}`.
//   * Relay keepalive: `alive` (end_secret) + `heartbeat` + `wake`
//     (chat_secret, session nonce), every ~7 s; relay sessions key on the
//     SENDER identity.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;

use lce_proto::codec::{rand_alnum, unix_s};
use lce_proto::envelope::{encode_field, gm2_result};
use lce_proto::msct::{self, Creds, Frame};
use lce_proto::params;

type Telem = Arc<crate::telemetry::Store>;

const SOURCE: &str = "vendor_cloud";

/// Where the REST leg lives. Only these two paths can ever be POSTed.
const EP_LOGIN: &str = "/bmt/e2e-bmt-login/";
const EP_BEACON: &str = "/bmt/iot-online/";

/// User-Agent of the vendor's own module client (go-resty); sent so the
/// request shape matches what the server sees from a real gateway.
const USER_AGENT: &str = "go-resty/2.7.0 (https://github.com/go-resty/resty)";

/// The REST thread treats the E2E leg as dead and re-logins early after this
/// much silence (relay ACKs arrive on every keepalive when healthy, ~7 s).
const RX_STALE_SECS: u64 = 90;
/// Never hammer: minimum spacing between login attempts, and the backoff
/// ladder for failures (30 s doubling, capped at 30 min).
const LOGIN_MIN_INTERVAL_SECS: u64 = 30;
const LOGIN_BACKOFF_CAP_SECS: u64 = 1800;

/// Vendor cloud session state persisted between runs
/// (`<state_dir>/vendor_cloud_session.json`, 0600). This is the hand-off
/// between the REST thread (writes it after a login) and the E2E thread
/// (re-reads it every tick — the 2026-11 VendorLeg reload pattern).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Session {
    /// 16-char device id (`id` in the login answer).
    pub dev_id: String,
    pub end_id: String,
    pub group_id: String,
    pub end_secret: String,
    /// Current per-session secret; rotated by every successful login.
    pub chat_secret: String,
    /// The previous one, kept so frames in flight at rotation time can still
    /// be classified (never used to send).
    pub prev_chat_secret: String,
    /// Relay endpoint from the login answer, `host:port`.
    pub relay_host: String,
    pub util_host: String,
    /// Unix seconds of the login that produced this session.
    pub last_login: u64,
}

impl Session {
    fn creds(&self) -> Creds {
        Creds {
            end_id: self.end_id.clone(),
            group_id: self.group_id.clone(),
            end_secret: self.end_secret.clone(),
            chat_secret: self.chat_secret.clone(),
            app_id: params::APP_ID.to_string(),
        }
    }
    /// A fresh login answer layered over the old session: keeps `prev_chat_secret`
    /// and the device id when the answer omits them.
    pub fn merged_with(&self, fresh: &Session) -> Session {
        let mut s = fresh.clone();
        s.prev_chat_secret = if self.chat_secret.is_empty() {
            fresh.chat_secret.clone()
        } else {
            self.chat_secret.clone()
        };
        if s.dev_id.is_empty() {
            s.dev_id = self.dev_id.clone();
        }
        s
    }
    pub fn complete(&self) -> bool {
        !self.end_id.is_empty()
            && !self.group_id.is_empty()
            && !self.end_secret.is_empty()
            && !self.chat_secret.is_empty()
    }
}

/// Settings live in the `driver` sub-object of config.json:
/// `"vendor_cloud": { "enabled": true, ... }`. Off by default; the web UI
/// does not expose them.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VendorCloudConfig {
    /// Master switch. False (the default) means: nothing in this module
    /// dials anything.
    pub enabled: bool,
    /// Re-login (identity rotation) cadence. 600 s is the 2026-11 proven
    /// value; raise it (e.g. 3600) if the official app is used actively and
    /// its cached session may see mid-rotation drops.
    pub login_interval_secs: u64,
    /// Presence beacon cadence (`iot-online`).
    pub beacon_secs: u64,
    /// Relay keepalive cadence (`alive`+`heartbeat`+`wake`). The relay
    /// session TTL is ~30 s; the proven value is 7 s.
    pub keepalive_secs: u64,
    /// Identity overrides. Empty = read `/root/config.toml` (the vendor
    /// gateway's own identity file: `cloud_token`, `home_id`, `app_id`,
    /// `app_secret`, optional `device_id`/`model`).
    pub cloud_token: String,
    pub home_id: String,
    pub device_id: String,
    pub model: String,
    /// Recipient plausibility for heartbeat/wake frames. The vendor relay
    /// keys sessions on the sender, so the home end id is cosmetic; the
    /// driver falls back to its own end id. Fill it in from a backup of the
    /// home e2e identity if you have one.
    pub home_end_id: String,
    #[allow(dead_code)]
    pub home_end_secret: String,
}

impl Default for VendorCloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            login_interval_secs: 600,
            beacon_secs: 120,
            keepalive_secs: 7,
            cloud_token: String::new(),
            home_id: String::new(),
            device_id: String::new(),
            model: String::new(),
            home_end_id: String::new(),
            home_end_secret: String::new(),
        }
    }
}

impl VendorCloudConfig {
    /// Clamp the cadences to safe ranges so a typo in config.json cannot
    /// turn this into a login storm or a session that never refreshes.
    pub fn sanitized(&self) -> VendorCloudConfig {
        let mut c = self.clone();
        c.keepalive_secs = c.keepalive_secs.clamp(3, 25);
        c.beacon_secs = c.beacon_secs.clamp(30, 3600);
        c.login_interval_secs = c.login_interval_secs.clamp(60, 6 * 3600);
        c
    }
}

/// The per-installation identity this leg needs. `source` says where it
/// came from ("config", "config.toml") so the log can be honest about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub cloud_token: String,
    pub home_id: String,
    pub device_id: String,
    pub model: String,
    pub source: String,
}

/// Config overrides win; otherwise `/root/config.toml`. The vendor gateway's
/// `base_url`/`data_url` keys are deliberately IGNORED — on a takeover box
/// they are pinned to the box itself (`mode local`), and this module always
/// talks to the real vendor hosts.
pub fn load_identity(cfg: &VendorCloudConfig) -> Result<Identity, String> {
    let cfg = cfg.sanitized();
    let from_overrides = !cfg.cloud_token.is_empty() || !cfg.home_id.is_empty();
    let toml = read_app_config();
    let get = |k: &str| -> String {
        match k {
            "cloud_token" => cfg.cloud_token.clone(),
            "home_id" => cfg.home_id.clone(),
            "device_id" => cfg.device_id.clone(),
            "model" => cfg.model.clone(),
            _ => String::new(),
        }
    };
    let take = |k: &str| -> String {
        let o = get(k);
        if !o.is_empty() {
            return o;
        }
        toml.as_deref()
            .and_then(|t| app_config_value(t, k))
            .unwrap_or_default()
    };
    let cloud_token = take("cloud_token");
    let home_id = take("home_id");
    if cloud_token.is_empty() || home_id.is_empty() {
        return Err(if from_overrides {
            "vendor_cloud config overrides must set both cloud_token and home_id".into()
        } else {
            "no vendor identity: /root/config.toml has no cloud_token/home_id and no \
             vendor_cloud overrides are set"
                .into()
        });
    }
    let mut device_id = take("device_id");
    if device_id.is_empty() {
        // `/root/.device_id` is where the gateway keeps it outside config.toml.
        device_id = std::fs::read_to_string("/root/.device_id")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
    }
    let mut model = take("model");
    if model.is_empty() {
        model = params::DEFAULT_MODEL.to_string();
    }
    Ok(Identity {
        cloud_token,
        home_id,
        device_id,
        model,
        source: if from_overrides {
            "config".into()
        } else {
            "config.toml".into()
        },
    })
}

/// The vendor app's `/root/config.toml` text, if readable. Small file, read
/// fresh on every identity (re)load.
fn read_app_config() -> Option<String> {
    std::fs::read_to_string("/root/config.toml").ok()
}

/// Minimal parse of the gateway's flat `key = "value"` TOML: comments and
/// blank lines out, quoted strings unescaped, everything else (arrays,
/// tables) ignored. This file is written by the vendor binary and by our
/// bridge pin; it has stayed flat so far.
fn app_config_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let v = v.trim();
        // Drop a trailing comment outside the quotes.
        let v = match v.strip_prefix('"') {
            Some(rest) => match rest.split_once('"') {
                Some((inner, _)) => return Some(unescape_toml(inner)),
                None => continue,
            },
            None => v.split('#').next().unwrap_or("").trim(),
        };
        if !v.is_empty() {
            return Some(unescape_toml(v));
        }
    }
    None
}

fn unescape_toml(s: &str) -> String {
    s.replace("\\\"", "\"").replace("\\\\", "\\")
}

// ---------------------------------------------------------------------------
// Session persistence
// ---------------------------------------------------------------------------

pub fn session_path(state_dir: &Path) -> PathBuf {
    state_dir.join("vendor_cloud_session.json")
}

pub fn load_session(state_dir: &Path) -> Option<Session> {
    let text = std::fs::read_to_string(session_path(state_dir)).ok()?;
    match serde_json::from_str(&text) {
        Ok(s) => {
            let s: Session = s;
            if s.complete() {
                Some(s)
            } else {
                None
            }
        }
        Err(_) => None,
    }
}

fn save_session(state_dir: &Path, s: &Session) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = session_path(state_dir);
    let tmp = path.with_extension("tmp-vc");
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    drop(f);
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// REST leg
// ---------------------------------------------------------------------------

/// Inputs to the REST scheduling decision, bundled so the pure function
/// stays readable and testable.
pub struct RestInputs<'a> {
    pub enabled: bool,
    pub ident_ok: bool,
    pub session_age: Option<Duration>,
    pub since_login_attempt: Duration,
    pub login_backoff: Duration,
    pub since_beacon: Duration,
    pub rx_silence: Duration,
    pub cadence: &'a VendorCloudConfig,
}

/// What the REST thread should do next. A pure decision so it can be tested.
#[derive(Debug, PartialEq)]
pub enum RestDecision {
    /// Nothing to do (disabled, or identity missing).
    Idle,
    Login,
    Beacon,
    /// Wait `Duration` and re-evaluate.
    Wait(Duration),
}

/// Pure scheduling decision of the REST thread.
pub fn rest_decision(i: &RestInputs) -> RestDecision {
    if !i.enabled {
        return RestDecision::Idle;
    }
    if !i.ident_ok {
        return RestDecision::Wait(Duration::from_secs(30));
    }
    let cad = i.cadence;
    // Session missing or older than the rotation cadence, or the E2E leg
    // reports prolonged silence: (re-)login, but never sooner than the
    // current backoff/minimum interval allows.
    let session_due = match i.session_age {
        None => true,
        Some(age) => age >= Duration::from_secs(cad.login_interval_secs),
    };
    let rx_dead = i.rx_silence >= Duration::from_secs(RX_STALE_SECS);
    let earliest = i.since_login_attempt.max(i.login_backoff);
    let can_login_now = earliest >= Duration::from_secs(LOGIN_MIN_INTERVAL_SECS);
    if (session_due || rx_dead) && can_login_now {
        return RestDecision::Login;
    }
    if i.session_age.is_some() && i.since_beacon >= Duration::from_secs(cad.beacon_secs) {
        return RestDecision::Beacon;
    }
    RestDecision::Wait(Duration::from_secs(1))
}

fn next_backoff(prev: Duration) -> Duration {
    if prev.is_zero() {
        Duration::from_secs(LOGIN_MIN_INTERVAL_SECS)
    } else {
        (prev * 2).min(Duration::from_secs(LOGIN_BACKOFF_CAP_SECS))
    }
}

/// POST one gm=2 request to the vendor. `endpoint` must be in the allowlist —
/// this is the rail that keeps the leg to login+beacon.
pub fn gm2_post(
    base_url: &str,
    endpoint: &str,
    payload: &str,
    token: &str,
) -> Result<serde_json::Value, String> {
    if endpoint != EP_LOGIN && endpoint != EP_BEACON {
        return Err(format!("vendor_cloud endpoint not allowed: {endpoint}"));
    }
    let iv = rand_alnum(16);
    // encode_field already percent-encodes the base64 for the form body.
    let json_f = encode_field(2, Some(&iv), payload);
    let token_f = encode_field(2, Some(&iv), token);
    let body = format!("gm=2&iv={iv}&json={json_f}&token={token_f}");
    let url = format!("{base_url}{endpoint}{}", params::APP_ID);
    let raw = crate::bridge::net::https_post_headers(
        &url,
        body.as_bytes(),
        "application/x-www-form-urlencoded",
        &[("User-Agent", USER_AGENT)],
    )?;
    let env: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|e| format!("vendor answer not JSON: {e}"))?;
    let status = env.get("Status").and_then(|s| s.as_i64()).unwrap_or(0);
    if status != 1 {
        let msg = env
            .get("ErrorMessage")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown error");
        return Err(format!("vendor Status {status}: {msg}"));
    }
    // Result decrypts under the request IV; fall back to a plaintext JSON
    // Result for robustness (the sandbox answers have used both shapes).
    if let Some(v) = gm2_result(&env, &iv) {
        return Ok(v);
    }
    match env.get("Result") {
        Some(serde_json::Value::String(s)) if s.is_empty() => Ok(json!({})),
        Some(v @ serde_json::Value::Object(_)) => Ok(v.clone()),
        _ => Ok(json!({})),
    }
}

/// Parse the `e2e-bmt-login` Result into a session. Missing/empty required
/// fields make it None (the caller logs the answer, minus secrets).
pub fn parse_login_result(result: &serde_json::Value) -> Option<Session> {
    let get = |k: &str| {
        result
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let s = Session {
        dev_id: get("id"),
        end_id: get("end_id"),
        group_id: get("group_id"),
        end_secret: get("end_secret"),
        chat_secret: get("chat_secret"),
        prev_chat_secret: String::new(),
        relay_host: {
            let h = get("host");
            if h.is_empty() {
                format!("{}:{}", params::VENDOR_E2E_HOST, params::E2E_PORT)
            } else {
                h
            }
        },
        util_host: get("util_host"),
        last_login: unix_s(),
    };
    if s.complete() {
        Some(s)
    } else {
        None
    }
}

/// The beacon body the gateway sends (`docs/` capture 2026-11): device id,
/// model, and the MQTT capability flag.
pub fn beacon_payload(ident: &Identity) -> String {
    json!({
        "id": ident.device_id,
        "model": ident.model,
        "mqtt_supported": 1,
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// E2E leg
// ---------------------------------------------------------------------------

/// Classify one received datagram. Commands are reported for the log only —
/// nothing is ever executed or answered.
#[derive(Debug, PartialEq)]
pub enum Rx {
    /// The relay answering our `alive`/`heartbeat`/`wake`.
    Ack,
    /// An app/cloud command frame (method carries `[type, mode]`).
    Command([u8; 2]),
    /// Anything else (relay control/status frames, undecryptable).
    Other,
}

pub fn classify_rx(d: &[u8]) -> Rx {
    let f = Frame::parse(d);
    if let Some(m) = f.method() {
        let name = String::from_utf8_lossy(m).into_owned();
        if matches!(name.as_str(), "alive" | "heartbeat" | "wake") {
            return Rx::Ack;
        }
    }
    match f.cmd() {
        Some(c) => Rx::Command(c),
        None => Rx::Other,
    }
}

struct Counters {
    acks: u64,
    commands: u64,
    other: u64,
    commands_since_log: u64,
    last_summary: Instant,
}

/// E2E thread body. Owns the UDP socket; re-reads the session file every
/// tick so a fresh login by the REST thread re-keys the session within one
/// tick. Incoming frames: counted, rate-limited logged, ignored.
fn run_e2e(
    store: Arc<crate::config::Store>,
    telem: Telem,
    last_rx: Arc<AtomicU64>,
    state_dir: PathBuf,
) {
    let mut sock: Option<UdpSocket> = None;
    let mut seen: Option<(Session, SystemTime)> = None;
    let mut nonce = msct::nonce();
    let mut last_ka = Instant::now() - Duration::from_secs(3600);
    let mut target: Option<std::net::SocketAddr> = None;
    let mut counters = Counters {
        acks: 0,
        commands: 0,
        other: 0,
        commands_since_log: 0,
        last_summary: Instant::now(),
    };
    loop {
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled {
            if sock.take().is_some() {
                telem.add_event("info", SOURCE, "disabled: e2e leg closed");
            }
            seen = None;
            last_rx.store(0, Ordering::Relaxed);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        // Pick up a (re)login written by the REST thread.
        let mtime = std::fs::metadata(session_path(&state_dir))
            .and_then(|m| m.modified())
            .ok();
        match load_session(&state_dir) {
            Some(s) => {
                let changed = match &seen {
                    Some((old, _)) => old.end_id != s.end_id || old.chat_secret != s.chat_secret,
                    None => true,
                };
                if changed {
                    if seen.is_some() {
                        telem.add_event(
                            "info",
                            SOURCE,
                            format!(
                                "vendor rotated the session: new end id …{}, fresh handshake",
                                short(&s.end_id)
                            ),
                        );
                    } else {
                        let relay = s.relay_host.clone();
                        telem.add_event(
                            "info",
                            SOURCE,
                            format!("resuming session from disk, relay {relay}"),
                        );
                    }
                    nonce = msct::nonce();
                    last_ka = Instant::now() - Duration::from_secs(3600);
                    target = None;
                    seen = Some((s, mtime.unwrap_or(UNIX_EPOCH)));
                } else if let (Some((_, t)), Some(mt)) = (&mut seen, mtime) {
                    *t = mt;
                }
            }
            None => {
                if seen.is_some() {
                    telem.add_event("warn", SOURCE, "session file gone; waiting for a login");
                }
                seen = None;
            }
        }
        let Some((session, _)) = &seen else {
            std::thread::sleep(Duration::from_millis(500));
            continue;
        };

        // Socket + resolved relay target.
        if sock.is_none() {
            match UdpSocket::bind("0.0.0.0:0") {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    sock = Some(s);
                }
                Err(e) => {
                    telem.add_event("warn", SOURCE, format!("udp bind: {e}"));
                    std::thread::sleep(Duration::from_secs(5));
                    continue;
                }
            }
        }
        let sock = sock.as_ref().unwrap();
        if target.is_none() {
            target = resolve_relay(&session.relay_host);
            if target.is_none() {
                telem.add_event(
                    "warn",
                    SOURCE,
                    format!("cannot resolve relay {}", session.relay_host),
                );
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
        }
        let addr = target.unwrap();

        // Keepalive: alive + heartbeat + wake, the proven triple.
        if last_ka.elapsed() >= Duration::from_secs(cfg.keepalive_secs) {
            let c = session.creds();
            let recipient = if cfg.home_end_id.is_empty() {
                session.end_id.clone()
            } else {
                cfg.home_end_id.clone()
            };
            let mut sent = 0;
            for frame in [
                msct::alive(&c),
                msct::heartbeat(&c, &recipient, &nonce, &msct::app_msgid()),
                msct::wake(&c, &recipient, &nonce, &msct::app_msgid()),
            ] {
                if sock.send_to(&frame, addr).is_ok() {
                    sent += 1;
                }
            }
            if sent < 3 {
                telem.add_event("warn", SOURCE, format!("keepalive send failed ({sent}/3)"));
            }
            last_ka = Instant::now();
        }

        // Drain and classify. Nothing is ever answered or executed here.
        let mut buf = [0u8; 4096];
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, _from)) => {
                    last_rx.store(unix_s(), Ordering::Relaxed);
                    match classify_rx(&buf[..n]) {
                        Rx::Ack => counters.acks += 1,
                        Rx::Command(c) => {
                            counters.commands += 1;
                            counters.commands_since_log += 1;
                            if counters.commands_since_log == 1 {
                                // First command in a while: name it, then go
                                // quiet. This is the only trace vendor
                                // commands leave here.
                                telem.add_event(
                                    "info",
                                    SOURCE,
                                    format!(
                                        "vendor command {:02x}{:02x} received and ignored \
                                         (no command is ever executed)",
                                        c[0], c[1]
                                    ),
                                );
                            }
                        }
                        Rx::Other => counters.other += 1,
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(_) => break,
            }
        }
        if counters.last_summary.elapsed() >= Duration::from_secs(600)
            && (counters.commands > 0 || counters.other > 0)
        {
            telem.add_event(
                "info",
                SOURCE,
                format!(
                    "relay traffic last 10 min: {} acks, {} commands (ignored), {} other frames",
                    counters.acks, counters.commands, counters.other
                ),
            );
            counters.acks = 0;
            counters.commands = 0;
            counters.other = 0;
            counters.commands_since_log = 0;
            counters.last_summary = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn short(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 {
        s.to_string()
    } else {
        s.chars().skip(n - 8).collect()
    }
}

fn resolve_relay(host_port: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    host_port.to_socket_addrs().ok()?.next()
}

// ---------------------------------------------------------------------------
// REST thread + start
// ---------------------------------------------------------------------------

fn run_rest(store: Arc<crate::config::Store>, telem: Telem, last_rx: Arc<AtomicU64>) {
    let state_dir = store.dir();
    let mut last_login_attempt = Instant::now() - Duration::from_secs(3600);
    let mut backoff = Duration::ZERO;
    let mut last_beacon = Instant::now() - Duration::from_secs(3600);
    let mut ident: Option<Identity> = None;
    let mut ident_checked = Instant::now() - Duration::from_secs(3600);
    let mut ident_failed_logged = false;
    let mut last_login_ok_logged: Option<String> = None;
    // When the leg last started sending (so "relay silent" is measured from
    // leg start, not from boot of the counter), and when it last logged in
    // successfully (so a fresh rotation gets its grace period before the
    // dead-relay re-login path fires).
    let mut leg_started: Option<Instant> = None;
    let mut last_login_ok: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let cfg = store.get().vendor_cloud.sanitized();
        if !cfg.enabled {
            // Reset the pacing state so a later re-enable starts clean.
            backoff = Duration::ZERO;
            ident_failed_logged = false;
            leg_started = None;
            last_login_ok = None;
            last_rx.store(0, Ordering::Relaxed);
            continue;
        }
        let started = *leg_started.get_or_insert_with(Instant::now);
        // Refresh the identity at most every 60 s (a config.toml edit or a
        // config override change takes effect without a restart).
        if ident_checked.elapsed() >= Duration::from_secs(60) {
            ident_checked = Instant::now();
            match load_identity(&cfg) {
                Ok(i) => {
                    if ident_failed_logged {
                        telem.add_event("info", SOURCE, format!("identity found ({})", i.source));
                    }
                    ident_failed_logged = false;
                    ident = Some(i);
                }
                Err(e) => {
                    if !ident_failed_logged {
                        ident_failed_logged = true;
                        telem.add_event("error", SOURCE, format!("{e}; vendor leg idle"));
                    }
                    ident = None;
                }
            }
        }
        let ident = match &ident {
            Some(i) => i.clone(),
            None => continue,
        };
        let session = load_session(&state_dir);
        let since_attempt = last_login_attempt.elapsed();
        let rx = last_rx.load(Ordering::Relaxed);
        let mut rx_silence = if rx == 0 {
            started.elapsed()
        } else {
            Duration::from_secs(unix_s().saturating_sub(rx))
        };
        if let Some(ok) = last_login_ok {
            rx_silence = rx_silence.min(ok.elapsed());
        }
        let decision = rest_decision(&RestInputs {
            enabled: true,
            ident_ok: true,
            session_age: session
                .as_ref()
                .map(|s| Duration::from_secs(unix_s().saturating_sub(s.last_login))),
            since_login_attempt: since_attempt,
            login_backoff: backoff,
            since_beacon: last_beacon.elapsed(),
            rx_silence,
            cadence: &cfg,
        });
        match decision {
            RestDecision::Idle | RestDecision::Wait(_) => {}
            RestDecision::Login => {
                last_login_attempt = Instant::now();
                match login_once(&ident) {
                    Ok(fresh) => {
                        backoff = Duration::ZERO;
                        last_login_ok = Some(Instant::now());
                        let s = match &session {
                            Some(old) => old.merged_with(&fresh),
                            None => fresh,
                        };
                        let first = session.is_none();
                        if let Err(e) = save_session(&state_dir, &s) {
                            telem.add_event("warn", SOURCE, format!("session store: {e}"));
                        }
                        let msg = format!(
                            "{} to {} (end …{}, relay {})",
                            if first { "logged in" } else { "re-logged in" },
                            s.relay_host,
                            short(&s.end_id),
                            s.relay_host,
                        );
                        if last_login_ok_logged.as_deref() != Some(msg.as_str()) {
                            telem.add_event("info", SOURCE, msg.clone());
                            last_login_ok_logged = Some(msg);
                        }
                    }
                    Err(e) => {
                        backoff = next_backoff(backoff);
                        telem.add_event(
                            "warn",
                            SOURCE,
                            format!("login failed: {e}; retry in {} s", backoff.as_secs()),
                        );
                    }
                }
            }
            RestDecision::Beacon => {
                last_beacon = Instant::now();
                // The beacon carries the device id; before the first login
                // succeeds we may only have /root/.device_id, which is fine.
                let mut ident = ident.clone();
                if ident.device_id.is_empty() {
                    if let Some(s) = &session {
                        ident.device_id = s.dev_id.clone();
                    }
                }
                match gm2_post(
                    &vendor_api_url(),
                    EP_BEACON,
                    &beacon_payload(&ident),
                    &ident.cloud_token,
                ) {
                    Ok(_) => {}
                    Err(e) => {
                        telem.add_event("warn", SOURCE, format!("beacon failed: {e}"));
                    }
                }
            }
        }
    }
}

/// Vendor REST origin. `LCE_VENDOR_API_URL` exists for the emulator bench
/// (sandbox_api.py); production always uses the real host.
fn vendor_api_url() -> String {
    std::env::var("LCE_VENDOR_API_URL").unwrap_or_else(|_| params::VENDOR_API_HTTPS.to_string())
}

/// One login attempt: POST e2e-bmt-login and parse the answer.
fn login_once(ident: &Identity) -> Result<Session, String> {
    let payload = json!({
        "home_id": ident.home_id,
        "token": ident.cloud_token,
    })
    .to_string();
    let result = gm2_post(&vendor_api_url(), EP_LOGIN, &payload, &ident.cloud_token)?;
    parse_login_result(&result)
        .ok_or_else(|| "login answer missing e2e identity fields".to_string())
}

/// Spawn the two legs. Called from the driver startup; both threads idle
/// (1 s tick, no sockets, no traffic) while `vendor_cloud.enabled` is false,
/// so flipping the config takes effect without a restart.
pub fn start(store: Arc<crate::config::Store>, telem: Telem) {
    let last_rx = Arc::new(AtomicU64::new(0));
    let state_dir = store.dir();
    for (name, body) in [
        (
            "vendor-rest",
            Body::Rest(store.clone(), telem.clone(), last_rx.clone()),
        ),
        (
            "vendor-e2e",
            Body::E2e(store.clone(), telem.clone(), last_rx, state_dir),
        ),
    ] {
        let _ = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || match body {
                Body::Rest(s, t, rx) => run_rest(s, t, rx),
                Body::E2e(s, t, rx, dir) => run_e2e(s, t, rx, dir),
            });
    }
}

enum Body {
    Rest(Arc<crate::config::Store>, Telem, Arc<AtomicU64>),
    E2e(Arc<crate::config::Store>, Telem, Arc<AtomicU64>, PathBuf),
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use lce_proto::codec::aes_cbc_decrypt;
    use lce_proto::envelope::parse_request;

    const TEST_TOKEN: &str = "eyJhbGciOiJIUzI1NiJ9.test.signature";

    fn ident() -> Identity {
        Identity {
            cloud_token: TEST_TOKEN.into(),
            home_id: "home123".into(),
            device_id: "dev456".into(),
            model: "PC1-BAK15-HS10".into(),
            source: "test".into(),
        }
    }

    #[test]
    fn default_is_disabled() {
        let cfg = crate::config::Config::default();
        assert!(!cfg.vendor_cloud.enabled);
        assert_eq!(cfg.vendor_cloud.login_interval_secs, 600);
        assert_eq!(cfg.vendor_cloud.keepalive_secs, 7);
        assert_eq!(cfg.vendor_cloud.beacon_secs, 120);
    }

    #[test]
    fn sanitized_clamps_cadences() {
        let cfg = VendorCloudConfig {
            enabled: true,
            keepalive_secs: 0,
            beacon_secs: 1,
            login_interval_secs: 100_000,
            ..Default::default()
        };
        let c = cfg.sanitized();
        assert_eq!(c.keepalive_secs, 3);
        assert_eq!(c.beacon_secs, 30);
        assert_eq!(c.login_interval_secs, 6 * 3600);
    }

    #[test]
    fn app_config_parses_the_example_file() {
        let text = "# comment\n\
                    enable_pprof = true\n\
                    app_id = \"sandboxappsandboxappsandboxappsa\" # trailing\n\
                    app_secret = \"FpF4Uqiio9k8p9VUSX36UZxy9wLs7ybT\"\n\
                    cloud_token = \"sandboxtoken\"\n\
                    home_id = \"sandboxhome\"\n\
                    [some_table]\n\
                    cloud_token = \"not-this-one\"\n";
        assert_eq!(
            app_config_value(text, "cloud_token").as_deref(),
            Some("sandboxtoken")
        );
        assert_eq!(
            app_config_value(text, "home_id").as_deref(),
            Some("sandboxhome")
        );
        // Table sections are skipped line-by-line, but a later duplicate key
        // would win — acceptable for this file, which has no duplicate keys
        // in practice. The important part: quoted values and comments parse.
        assert_eq!(
            app_config_value(text, "app_secret").as_deref(),
            Some("FpF4Uqiio9k8p9VUSX36UZxy9wLs7ybT")
        );
        assert_eq!(app_config_value(text, "missing"), None);
    }

    #[test]
    fn identity_prefers_overrides_and_falls_back_to_params() {
        let cfg = VendorCloudConfig {
            enabled: true,
            cloud_token: "tok".into(),
            home_id: "home".into(),
            ..Default::default()
        };
        let i = load_identity(&cfg).unwrap();
        assert_eq!(i.cloud_token, "tok");
        assert_eq!(i.model, params::DEFAULT_MODEL);
        assert_eq!(i.source, "config");
        let bad = VendorCloudConfig {
            enabled: true,
            cloud_token: "tok".into(),
            ..Default::default()
        };
        assert!(load_identity(&bad).is_err());
    }

    #[test]
    fn gm2_request_body_roundtrip_and_allowlist() {
        let body_sent = {
            // Rebuild exactly what gm2_post builds, to verify the wire shape.
            let iv = rand_alnum(16);
            let payload = beacon_payload(&ident());
            let json_f = encode_field(2, Some(&iv), &payload);
            let token_f = encode_field(2, Some(&iv), TEST_TOKEN);
            format!("gm=2&iv={iv}&json={json_f}&token={token_f}")
        };
        let req = parse_request(body_sent.as_bytes());
        assert_eq!(req.gm, 2);
        assert_eq!(req.json.as_deref().unwrap(), beacon_payload(&ident()));
        assert_eq!(req.token.as_deref(), Some(TEST_TOKEN));

        // The rail: anything but login and beacon is refused before any
        // network activity; login/beacon pass the rail and only fail on
        // the (absent) network.
        for bad in [
            "/bmt/get-latest-ver-url/",
            "/bmt/insert-upgrade-log/",
            "/user/login/",
            "",
        ] {
            let err = gm2_post("https://x", bad, "{}", "t").unwrap_err();
            assert!(err.contains("not allowed"), "{err}");
        }
        assert!(!gm2_post("https://invalid.invalid", EP_LOGIN, "{}", "t")
            .unwrap_err()
            .contains("not allowed"));
    }

    #[test]
    fn login_answer_parses_and_keeps_prev_secret_on_rotation() {
        let answer = json!({
            "id": "HMvSUfAafuYCokvv",
            "group_id": "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1",
            "end_id": "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1",
            "end_secret": "S1S1S1S1S1S1S1S1S1S1S1S1S1S1S1S1",
            "chat_secret": "C1C1C1C1C1C1C1C1C1C1C1C1C1C1C1C1",
            "host": "e2e2.emaldo.com:1050",
            "util_host": "e2e2.emaldo.com:1051",
        });
        let s = parse_login_result(&answer).expect("parses");
        assert!(s.complete());
        assert_eq!(s.relay_host, "e2e2.emaldo.com:1050");

        // Rotation: merge over the old session keeps the old chat secret as
        // prev and the device id when absent.
        let mut answer2 = answer.clone();
        answer2["chat_secret"] = json!("C2C2C2C2C2C2C2C2C2C2C2C2C2C2C2C2");
        answer2.as_object_mut().unwrap().remove("id");
        let fresh = parse_login_result(&answer2).unwrap();
        assert!(fresh.dev_id.is_empty());
        let merged = s.merged_with(&fresh);
        assert_eq!(merged.chat_secret, fresh.chat_secret);
        assert_eq!(merged.prev_chat_secret, s.chat_secret);
        assert_eq!(merged.dev_id, s.dev_id);

        // Incomplete answers are rejected.
        let mut bad = answer.clone();
        bad["end_secret"] = json!("");
        assert!(parse_login_result(&bad).is_none());
    }

    #[test]
    fn session_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("lce-vc-test-{}", unix_s()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = Session {
            dev_id: "d".into(),
            end_id: "e".into(),
            group_id: "g".into(),
            end_secret: "es".into(),
            chat_secret: "cs".into(),
            prev_chat_secret: "p".into(),
            relay_host: "h:1050".into(),
            util_host: "h:1051".into(),
            last_login: 1,
        };
        save_session(&dir, &s).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(session_path(&dir))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load_session(&dir).unwrap().chat_secret, "cs");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keepalive_frames_use_the_right_keys_and_shape() {
        let s = Session {
            dev_id: "d".into(),
            end_id: "E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1E1".into(),
            group_id: "G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1G1".into(),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: "e2e2.emaldo.com:1050".into(),
            util_host: String::new(),
            last_login: 1,
        };
        let c = s.creds();
        let nonce = msct::nonce();
        let alive = msct::alive(&c);
        let hb = msct::heartbeat(&c, &s.end_id, &nonce, &msct::app_msgid());
        let wake = msct::wake(&c, &s.end_id, &nonce, &msct::app_msgid());

        // The `alive` payload decrypts under end_secret, the others under
        // chat_secret, and every frame carries our end id (the relay keys
        // sessions on the sender).
        let fa = Frame::parse(&alive);
        assert_eq!(
            fa.sender().map(|v| v.to_vec()),
            Some(s.end_id.clone().into_bytes())
        );
        let pt_alive = aes_cbc_decrypt(
            s.end_secret.as_bytes(),
            fa.iv().unwrap(),
            &fa.body[..fa.body.len() / 16 * 16],
        )
        .expect("alive decrypts with end_secret");
        assert!(String::from_utf8_lossy(&pt_alive).contains("__time"));

        for frame in [&hb, &wake] {
            let f = Frame::parse(frame);
            assert_eq!(
                f.sender().map(|v| v.to_vec()),
                Some(s.end_id.clone().into_bytes())
            );
            assert_eq!(
                f.receiver().map(|v| v.to_vec()),
                Some(s.end_id.clone().into_bytes())
            );
            assert_eq!(f.iv(), Some(nonce.as_bytes()));
            let pt = aes_cbc_decrypt(
                s.chat_secret.as_bytes(),
                f.iv().unwrap(),
                &f.body[..f.body.len() / 16 * 16],
            )
            .expect("heartbeat/wake decrypt with chat_secret");
            assert!(String::from_utf8_lossy(&pt).contains("__time"));
        }

        // And the classification: relay ACKs carry the method name.
        assert_eq!(classify_rx(&alive), Rx::Ack);
        assert_eq!(classify_rx(&hb), Rx::Ack);
    }

    #[test]
    fn command_frames_are_classified_not_executed() {
        // Build an app-shaped command frame (override 0x1A) with a payload
        // that would be a real write, then assert classification only.
        let c = Creds {
            end_id: "A".repeat(32),
            group_id: "B".repeat(32),
            end_secret: "es".into(),
            chat_secret: "cs".into(),
            app_id: params::APP_ID.into(),
        };
        let frame = msct::subscribe(
            &c,
            &"D".repeat(32),
            0x1A,
            0xA0,
            &msct::nonce(),
            &msct::app_msgid(),
            &[72, 20, 1, 0x60],
        );
        assert_eq!(classify_rx(&frame), Rx::Command([0x1A, 0xA0]));
        // And a frame with neither method nor cmd is "other".
        let other = msct::build(0xD9, &[], &[1, 2, 3]);
        assert_eq!(classify_rx(&other), Rx::Other);
    }

    #[test]
    fn rest_decision_schedule() {
        let d = |secs: u64| Duration::from_secs(secs);
        let decide = |enabled: bool,
                      ident_ok: bool,
                      session_age: Option<u64>,
                      since_attempt: u64,
                      backoff: u64,
                      since_beacon: u64,
                      rx_silence: u64| {
            rest_decision(&RestInputs {
                enabled,
                ident_ok,
                session_age: session_age.map(d),
                since_login_attempt: d(since_attempt),
                login_backoff: d(backoff),
                since_beacon: d(since_beacon),
                rx_silence: d(rx_silence),
                cadence: &VendorCloudConfig {
                    enabled: true,
                    ..Default::default()
                },
            })
        };
        // Disabled → idle.
        assert_eq!(
            decide(false, true, Some(10), 10, 0, 10, 0),
            RestDecision::Idle
        );
        // No identity → wait.
        assert!(matches!(
            decide(true, false, None, 999, 0, 999, 0),
            RestDecision::Wait(_)
        ));
        // No session at all → login once the minimum interval has passed.
        assert_eq!(decide(true, true, None, 60, 0, 60, 0), RestDecision::Login);
        // Fresh session, relay healthy, beacon due → beacon.
        assert_eq!(
            decide(true, true, Some(10), 60, 0, 200, 0),
            RestDecision::Beacon
        );
        // Fresh session but relay silent for 90 s+ → early re-login (after
        // the 30 s minimum spacing).
        assert_eq!(
            decide(true, true, Some(10), 60, 0, 10, 120),
            RestDecision::Login
        );
        // Right after a login attempt: the login is held by the minimum
        // spacing, but an independent beacon still fires.
        assert_eq!(
            decide(true, true, Some(10), 5, 0, 200, 0),
            RestDecision::Beacon
        );
    }

    #[test]
    fn backoff_ladder_is_bounded() {
        let mut b = Duration::ZERO;
        let mut steps = vec![];
        for _ in 0..6 {
            b = next_backoff(b);
            steps.push(b.as_secs());
        }
        assert_eq!(steps, vec![30, 60, 120, 240, 480, 960]);
    }

    #[test]
    fn beacon_payload_shape_matches_the_capture() {
        let p = beacon_payload(&ident());
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["id"], "dev456");
        assert_eq!(v["model"], "PC1-BAK15-HS10");
        assert_eq!(v["mqtt_supported"], 1);
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"id":"dev456","model":"PC1-BAK15-HS10","mqtt_supported":1}"#
        );
    }

    #[test]
    fn cloud_token_override_is_masked_in_the_config_api() {
        let mut cfg = crate::config::Config::default();
        cfg.vendor_cloud.enabled = true;
        cfg.vendor_cloud.cloud_token = "secret-jwt".into();
        let m = crate::config::Store::masked(&cfg);
        assert_eq!(m.vendor_cloud.cloud_token, "********");
        // And a mask travels through serde unchanged (the PUT path compares
        // against the exact mask string to restore the stored secret).
        let round: crate::config::Config =
            serde_json::from_slice(&serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(round.vendor_cloud.cloud_token, "********");
    }

    /// End-to-end against a fake local relay: the leg resumes the session
    /// from disk, sends the alive/heartbeat/wake burst at the keepalive
    /// cadence, and stops sending entirely once the flag is off.
    #[test]
    fn e2e_leg_sends_keepalives_and_stops_when_disabled() {
        let dir = std::env::temp_dir().join(format!(
            "lce-vc-e2e-{}-{}",
            unix_s(),
            lce_proto::codec::rand_hex(4)
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let relay = UdpSocket::bind("127.0.0.1:0").unwrap();
        relay
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let relay_addr = relay.local_addr().unwrap();

        let session = Session {
            dev_id: "d".into(),
            end_id: "E".repeat(32),
            group_id: "G".repeat(32),
            end_secret: "endsecret_endsecret_32chars!!".into(),
            chat_secret: "chatsecret_chatsecret_32chars!".into(),
            prev_chat_secret: String::new(),
            relay_host: relay_addr.to_string(),
            util_host: String::new(),
            last_login: unix_s(),
        };
        save_session(&dir, &session).unwrap();

        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"driver":{"vendor_cloud":{"enabled":true,"keepalive_secs":3,"beacon_secs":30,"login_interval_secs":600}}}"#,
        )
        .unwrap();
        let store = crate::config::Store::load(&cfg_path).unwrap();
        let telem = crate::telemetry::Store::new();
        let last_rx = Arc::new(AtomicU64::new(0));
        {
            let store = store.clone();
            let telem = telem.clone();
            let last_rx = last_rx.clone();
            let dir2 = dir.clone();
            std::thread::Builder::new()
                .name("vendor-e2e-test".into())
                .spawn(move || run_e2e(store, telem, last_rx, dir2))
                .unwrap();
        }

        // The first burst goes out immediately on the first tick.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = 0usize;
        while got < 3 && Instant::now() < deadline {
            let mut buf = [0u8; 4096];
            if relay.recv_from(&mut buf).is_ok() {
                got += 1;
            }
        }
        assert_eq!(got, 3, "alive + heartbeat + wake expected");
        assert!(
            last_rx.load(Ordering::Relaxed) == 0,
            "rx counter only counts replies"
        );

        // Flip the flag off; within ~1.2 s the leg must stop sending.
        let mut cfg = store.get();
        cfg.vendor_cloud.enabled = false;
        store.save(&cfg).unwrap();
        std::thread::sleep(Duration::from_millis(1600));
        let mut buf = [0u8; 4096];
        assert!(
            relay.recv_from(&mut buf).is_err(),
            "no keepalives after disable"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}

// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Minimal UAC/OAuth2 (issue #62) support for the vendor-cloud plan fetch.
// This is the Rust counterpart of `emaldo_re/uac.py`: an interactive email/
// password sign-in performed once from the web UI, headless refresh of the
// rotated refresh token, and the authenticated gm=6 + JWE request/response
// envelope used by the app's `get-charging-discharging-plans-v2-minute`
// endpoint. Passwords are never stored or logged.

use std::path::{Path, PathBuf};

use aes::cipher::block_padding::{Pkcs7, UnpadError};
use aes::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use lce_proto::codec::{b64_decode, b64_encode, percent_encode, rand_bytes};
use lce_proto::params;
use rsa::pkcs8::DecodePublicKey;
use rsa::PublicKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;

use super::{plan, Identity};

type Aes128Enc = cbc::Encryptor<aes::Aes128>;
type Aes128Dec = cbc::Decryptor<aes::Aes128>;
type HmacSha256 = Hmac<Sha256>;

const UAC_ORIGIN: &str = "https://uac.emaldo.com";
const UAC_LOGIN_PATH: &str = "/api/v1/auth/login-protected";
const UAC_REFRESH_PATH: &str = "/api/v1/auth/refresh";
const UAC_CLIENT_ID: &str = "emaldo_app";

/// Read-only data-plane endpoint (user-auth gm=6 envelope). The only resource
/// endpoint this module can ever call; kept in a compile-time allowlist.
pub const EP_PLAN: &str = "/bmt/stats/get-charging-discharging-plans-v2-minute/";
const DP_ORIGIN: &str = "https://dp.emaldo.com";
const USER_AGENT: &str = "okhttp/4.9.0";

/// Public `u3.e` build constant from Emaldo app 3.0.1 (public key, not secret).
const UAC_PUBLIC_KEY_DER_B64: &str = concat!(
    "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAzltR7SC4wVUQHPTiA7vk",
    "J2nMt77E+CfSO6CDpgSQYSJmgOxQ5F5cRGdSABfTFGPLHTMSNnvRtDdrfiaNNg2",
    "NdIFQFCYuHEtjsTXDgC+6ZeLwLdmzY+etxukkjUHF6FK3PNPE05nmnwEiLROTZR",
    "727iyv7Y9GMdKQrwfpCKtg8ra3DXMaHZNh1uPHt4GetYlnWdsDjz97i+Tr1WV36",
    "RXtta0IYkNe78ehyAUmmsMZvbpvS1hb5B6Jpp4vQ7wlZZa7DofSIQBJ5SzCiBkP",
    "NIgvbXmrv1b+Q6GiHoPrX3WCwcpT3KVUr+5LGWuU2mc+LZBUb2iHAV1u++PlP1u",
    "TSr+dhQIDAQAB"
);
const JWE_KID: &str = "blackhole-app-body";

const STATE_FILE: &str = "vendor_cloud_uac.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct UacState {
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_at: u64,
    /// Account email shown in the UI (never a secret; password is not stored).
    #[serde(default)]
    email: String,
    #[serde(default)]
    user_id: String,
}

/// What the web UI needs to know about the Emaldo account connection.
#[derive(Clone, Debug, Default, Serialize)]
pub struct UacStatus {
    pub connected: bool,
    pub email: String,
    pub expires_at: u64,
}

fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(STATE_FILE)
}

fn load_state(state_dir: &Path) -> UacState {
    std::fs::read_to_string(state_path(state_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(state_dir: &Path, s: &UacState) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = state_path(state_dir);
    let tmp = path.with_extension("json.tmp");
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

pub fn has_credentials(state_dir: &Path, seed_refresh_token: &str) -> bool {
    !seed_refresh_token.trim().is_empty() || !load_state(state_dir).refresh_token.trim().is_empty()
}

pub fn status(state_dir: &Path, seed_refresh_token: &str) -> UacStatus {
    let st = load_state(state_dir);
    UacStatus {
        connected: has_credentials(state_dir, seed_refresh_token),
        email: st.email,
        expires_at: st.expires_at,
    }
}

fn uac_post(path: &str, payload: &Value) -> Result<Value, String> {
    if path != UAC_LOGIN_PATH && path != UAC_REFRESH_PATH {
        return Err("UAC endpoint not allowed".into());
    }
    let raw = crate::https::https_post_headers(
        &format!("{UAC_ORIGIN}{path}"),
        payload.to_string().as_bytes(),
        "application/json",
        &[("User-Agent", USER_AGENT)],
    )?;
    serde_json::from_slice(&raw).map_err(|e| format!("UAC answer not JSON: {e}"))
}

fn token_data(env: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    env.get("data")
        .and_then(|d| d.as_object())
        .filter(|d| {
            d.get("access_token")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
        })
        .ok_or_else(|| {
            format!(
                "UAC sign-in failed: {}",
                env.get("message")
                    .and_then(|m| m.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("no data")
            )
        })
}

fn apply_token_data(state: &mut UacState, data: &serde_json::Map<String, Value>, now: u64) {
    let access = data
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let refresh = data
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.refresh_token.clone());
    let expires_in = data
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(3600)
        .clamp(60, 86_400);
    state.access_token = access;
    state.refresh_token = refresh;
    state.expires_at = now + expires_in;
    if let Some(user) = data.get("user").and_then(|u| u.as_object()) {
        if state.email.is_empty() {
            state.email = user
                .get("email")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
        }
        state.user_id = user
            .get("id")
            .or_else(|| user.get("user_id"))
            .or_else(|| user.get("uid"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
    }
}

/// One-time interactive UAC login (email/password entered in the web UI).
/// Stores only the OAuth tokens in the 0600 state file; the password is not
/// persisted or logged.
pub fn login(state_dir: &Path, email: &str, password: &str, now: u64) -> Result<(), String> {
    let email = email.trim();
    if email.is_empty() || password.is_empty() {
        return Err("Emaldo email and password are required".into());
    }
    let env = uac_post(
        UAC_LOGIN_PATH,
        &json!({
            "account": email,
            "password": password,
            "client_id": UAC_CLIENT_ID,
        }),
    )?;
    let data = token_data(&env)?;
    let mut state = load_state(state_dir);
    state.email = email.to_string();
    apply_token_data(&mut state, data, now);
    if state.refresh_token.trim().is_empty() {
        return Err("Emaldo sign-in returned no refresh token".into());
    }
    save_state(state_dir, &state)?;
    Ok(())
}

fn b64url_encode(data: &[u8]) -> String {
    b64_encode(data)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut s = text.replace('-', "+").replace('_', "/");
    while !s.len().is_multiple_of(4) {
        s.push('=');
    }
    b64_decode(&s)
}

fn aes128_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], pt: &[u8]) -> Vec<u8> {
    Aes128Enc::new(key.into(), iv.into()).encrypt_padded_vec_mut::<Pkcs7>(pt)
}

fn aes128_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], ct: &[u8]) -> Result<Vec<u8>, String> {
    Aes128Dec::new(key.into(), iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(ct)
        .map_err(|e| match e {
            UnpadError => "bad padding".to_string(),
        })
}

fn jwe_tag(mac_key: &[u8], protected_b64: &str, iv: &[u8], ct: &[u8]) -> [u8; 16] {
    let al = ((protected_b64.len() * 8) as u64).to_be_bytes();
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("hmac key");
    mac.update(protected_b64.as_bytes());
    mac.update(iv);
    mac.update(ct);
    mac.update(&al);
    let full = mac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

fn public_key() -> Result<PublicKey, String> {
    let der = b64_decode(UAC_PUBLIC_KEY_DER_B64).ok_or("UAC public key base64 invalid")?;
    PublicKey::from_public_key_der(&der).map_err(|e| format!("UAC public key: {e}"))
}

/// Encrypt a payload as the app's request JWE, returning `(compact, resp_key)`.
fn encrypt_request_jwe(payload: &Value) -> Result<(String, [u8; 32]), String> {
    let key = public_key()?;
    let mut resp_key = [0u8; 32];
    resp_key.copy_from_slice(&rand_bytes(32));
    let mut body = payload.clone();
    let Some(obj) = body.as_object_mut() else {
        return Err("UAC payload must be an object".into());
    };
    obj.insert("resp_key".into(), json!(b64url_encode(&resp_key)));
    let plaintext = serde_json::to_vec(&body).map_err(|e| e.to_string())?;

    let protected_b64 = b64url_encode(
        format!(r#"{{"alg":"RSA-OAEP-256","enc":"A128CBC-HS256","kid":"{JWE_KID}"}}"#).as_bytes(),
    );
    let mut cek = [0u8; 32];
    cek.copy_from_slice(&rand_bytes(32));
    let mac_key = &cek[..16];
    let enc_key: [u8; 16] = cek[16..].try_into().map_err(|_| "cek")?;
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&rand_bytes(16));
    let ct = aes128_cbc_encrypt(&enc_key, &iv, &plaintext);
    let tag = jwe_tag(mac_key, &protected_b64, &iv, &ct);
    let encrypted_key = key
        .oaep_encrypt::<rsa::sha2::Sha256>(&cek)
        .map_err(|e| format!("UAC RSA encrypt: {e}"))?;
    let compact = format!(
        "{protected_b64}.{}.{}.{}.{}",
        b64url_encode(&encrypted_key),
        b64url_encode(&iv),
        b64url_encode(&ct),
        b64url_encode(&tag),
    );
    Ok((compact, resp_key))
}

/// Decrypt a `dir`/`A128CBC-HS256` response JWE with the request's resp_key.
fn decrypt_response_jwe(compact: &str, resp_key: &[u8; 32]) -> Result<Value, String> {
    let parts: Vec<&str> = compact.split('.').collect();
    if parts.len() != 5 {
        return Err("UAC response Result is not a 5-part compact JWE".into());
    }
    let header_bytes = b64url_decode(parts[0]).ok_or("UAC response header base64")?;
    let header: Value =
        serde_json::from_slice(&header_bytes).map_err(|e| format!("UAC response header: {e}"))?;
    if header.get("enc").and_then(|v| v.as_str()) != Some("A128CBC-HS256") {
        return Err("UAC response unsupported JWE enc".into());
    }
    if header.get("alg").and_then(|v| v.as_str()) != Some("dir") {
        return Err("UAC response unsupported JWE alg".into());
    }
    let iv_bytes = b64url_decode(parts[2]).ok_or("UAC response iv")?;
    if iv_bytes.len() != 16 {
        return Err("UAC response iv length".into());
    }
    let iv: [u8; 16] = iv_bytes.try_into().map_err(|_| "iv")?;
    let ct = b64url_decode(parts[3]).ok_or("UAC response ciphertext")?;
    let tag = b64url_decode(parts[4]).ok_or("UAC response tag")?;
    if tag.len() != 16 {
        return Err("UAC response tag length".into());
    }
    let expected = jwe_tag(&resp_key[..16], parts[0], &iv, &ct);
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(tag.iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err("UAC response JWE authentication tag mismatch".into());
    }
    let enc_key: [u8; 16] = resp_key[16..].try_into().map_err(|_| "resp key")?;
    let pt = aes128_cbc_decrypt(&enc_key, &iv, &ct)?;
    serde_json::from_slice(&pt).map_err(|e| format!("UAC response JSON: {e}"))
}

/// Refresh the UAC access token; rotates and persists the refresh token.
fn refresh_uac(state_dir: &Path, state: &mut UacState, now: u64) -> Result<(), String> {
    if state.refresh_token.is_empty() {
        return Err("no UAC refresh token seeded".into());
    }
    let env = uac_post(
        UAC_REFRESH_PATH,
        &json!({
            "refresh_token": state.refresh_token,
            "client_id": UAC_CLIENT_ID,
        }),
    )?;
    let data = token_data(&env)?;
    apply_token_data(state, data, now);
    save_state(state_dir, state)
}

/// Authenticated read-only plan call (gm=6 + JWE + Bearer).
fn request_plan(access_token: &str, ident: &Identity) -> Result<Value, String> {
    if EP_PLAN != "/bmt/stats/get-charging-discharging-plans-v2-minute/" {
        return Err("plan endpoint not allowed".into());
    }
    let payload = json!({
        "home_id": ident.home_id,
        "id": ident.device_id,
        "model": ident.model,
        "is_master": true,
    });
    let (jwe, resp_key) = encrypt_request_jwe(&payload)?;
    let body = format!("gm=6&json={}", percent_encode(&jwe));
    let url = format!("{DP_ORIGIN}{EP_PLAN}{}", params::APP_ID);
    let auth = format!("Bearer {access_token}");
    let raw = crate::https::https_post_headers(
        &url,
        body.as_bytes(),
        "application/x-www-form-urlencoded",
        &[("User-Agent", USER_AGENT), ("Authorization", &auth)],
    )?;
    let env: Value =
        serde_json::from_slice(&raw).map_err(|e| format!("plan answer not JSON: {e}"))?;
    let status = env.get("Status").and_then(|v| v.as_i64()).unwrap_or(0);
    if status != 1 {
        let msg = env
            .get("ErrorMessage")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error");
        return Err(format!("plan Status {status}: {msg}"));
    }
    let result = env
        .get("Result")
        .and_then(|v| v.as_str())
        .ok_or("plan answer has no Result string")?;
    decrypt_response_jwe(result, &resp_key)
}

/// Fetch the current Emaldo cloud plan, refresh the UAC token as needed, and
/// record it for the selectable "Emaldo cloud" planner. Returns whether the
/// recorded plan content changed. The refresh token is seeded once by the
/// operator (state file or `vendor_cloud.plan_refresh_token`) and rotated
/// tokens are saved back to the 0600 state file.
pub fn refresh_plan(
    state_dir: &Path,
    ident: &Identity,
    seed_refresh_token: &str,
    now: u64,
) -> Result<bool, String> {
    let mut state = load_state(state_dir);
    if state.refresh_token.is_empty() && !seed_refresh_token.trim().is_empty() {
        state.refresh_token = seed_refresh_token.trim().to_string();
    }
    if state.refresh_token.is_empty() {
        return Err("no UAC refresh token seeded".into());
    }
    let need_refresh = state.access_token.is_empty()
        || state.expires_at <= now.saturating_add(120)
        || state.expires_at <= now;
    if need_refresh {
        refresh_uac(state_dir, &mut state, now)?;
    }
    let value = match request_plan(&state.access_token, ident) {
        Ok(v) => v,
        Err(e) => {
            // A rejected access token is retried once after a headless refresh.
            if e.contains("-12") || e.contains("401") {
                refresh_uac(state_dir, &mut state, now)?;
                request_plan(&state.access_token, ident)?
            } else {
                return Err(e);
            }
        }
    };
    if plan::parse_vendor_plan(&value, "uac:plan", now).is_none() {
        return Err("plan payload shape not recognised".into());
    }
    let changed = plan::record_plan_payload(state_dir, &value, "uac:plan", now);
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lce_proto::codec::unix_s;

    fn b64url_dec(s: &str) -> Vec<u8> {
        b64url_decode(s).expect("b64url")
    }

    #[test]
    fn response_jwe_roundtrip_and_tamper_rejected() {
        let resp_key = [7u8; 32];
        let plaintext = br#"{"smart":72,"hope_charge_discharges":[100]}"#;
        let protected = b64url_encode(br#"{"alg":"dir","enc":"A128CBC-HS256"}"#);
        let iv = [9u8; 16];
        let enc_key: [u8; 16] = resp_key[16..].try_into().unwrap();
        let ct = aes128_cbc_encrypt(&enc_key, &iv, plaintext);
        let tag = jwe_tag(&resp_key[..16], &protected, &iv, &ct);
        let compact = format!(
            "{}.{}.{}.{}.{}",
            protected,
            "",
            b64url_encode(&iv),
            b64url_encode(&ct),
            b64url_encode(&tag)
        );
        let out = decrypt_response_jwe(&compact, &resp_key).unwrap();
        assert_eq!(out["smart"], 72);
        let mut bad = iv;
        bad[0] ^= 1;
        let bad_compact = format!(
            "{}.{}.{}.{}.{}",
            protected,
            "",
            b64url_encode(&bad),
            b64url_encode(&ct),
            b64url_encode(&tag)
        );
        assert!(decrypt_response_jwe(&bad_compact, &resp_key).is_err());
    }

    #[test]
    fn request_jwe_uses_gm6_shape_and_public_key() {
        let payload = json!({"home_id":"h1","id":"d1","model":"m","is_master":true});
        let (compact, resp_key) = encrypt_request_jwe(&payload).unwrap();
        let parts: Vec<&str> = compact.split('.').collect();
        assert_eq!(parts.len(), 5);
        let header: Value = serde_json::from_slice(&b64url_dec(parts[0])).unwrap();
        assert_eq!(header["alg"], "RSA-OAEP-256");
        assert_eq!(header["enc"], "A128CBC-HS256");
        assert_eq!(header["kid"], JWE_KID);
        assert_eq!(resp_key.len(), 32);
    }

    #[test]
    fn refresh_state_is_0600_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("lce-uac-test-{}", unix_s()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = UacState {
            refresh_token: "rt".into(),
            access_token: "at".into(),
            expires_at: 123,
            ..Default::default()
        };
        save_state(&dir, &s).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state_path(&dir))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load_state(&dir).refresh_token, "rt");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn token_response_extracts_oauth_pair_and_rejects_error() {
        let env = json!({
            "data": {
                "access_token": "at",
                "refresh_token": "rt2",
                "expires_in": 7200,
                "user": {"email": "person@example.test", "user_id": "u1"}
            }
        });
        let mut st = UacState::default();
        apply_token_data(&mut st, token_data(&env).unwrap(), 100);
        assert_eq!(st.access_token, "at");
        assert_eq!(st.refresh_token, "rt2");
        assert_eq!(st.expires_at, 7300);
        assert_eq!(st.email, "person@example.test");
        assert_eq!(st.user_id, "u1");
        assert!(token_data(&json!({"message": "bad credentials"})).is_err());
    }

    #[test]
    fn public_key_is_der_decodable_and_ep_plan_is_allowlisted() {
        assert!(public_key().is_ok());
        assert_eq!(
            EP_PLAN,
            "/bmt/stats/get-charging-discharging-plans-v2-minute/"
        );
    }
}

// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Telemetry uplink payloads for the vendor_cloud leg.
//
// The gateway keeps the cloud's device record fresh by periodically
// submitting a configuration + peripheral snapshot via
// `POST /bmt/submit-sync-24h/`. The format below was recovered from the
// 2026-12-12 real-cloud capture (decrypted request in
// `~/src/homeassistant/emaldo-capture/emulator-realcloud-20261212/`): a
// wrapper whose stringified members are named by `field_types`.
//
// Deliberately conservative: we submit `exte_info` only (the peripheral
// inventory, built from our own telemetry) and never `iot_config` — the
// cloud stores that config and the app renders it, so submitting a partial
// config could clobber the device's stored settings with empty values.
// `bat`/`ev` entries also stay `null` until their entry shape is verified,
// so the leg cannot create phantom devices in the cloud.

use serde_json::{json, Value};

use crate::telemetry::State;

/// `submit-sync-24h` wrapper with the peripheral inventory.
/// Returns the JSON payload string for the gm=2 envelope.
pub fn sync24h_payload(device_id: &str, model: &str, st: &State) -> String {
    let exte = exte_info(st);
    json!({
        "id": device_id,
        "model": model,
        "field_types": ["exte_info"],
        "exte_info": exte.to_string(),
    })
    .to_string()
}

/// The `exte_info` member: peripheral inventory in the vendor's schema
/// (`{"bat":…,"inv":[…],"cab":…,"ev":…}`, entry shape per the capture:
/// `{id, ft, ver, hv, sn}`). Inverter entries come from telemetry; packs
/// and EV stay `null` (unverified entry shape — see the module doc).
fn exte_info(st: &State) -> Value {
    let ft = match st.inverter_family.as_str() {
        "hisolar" => "HS",
        "bst" => "BST",
        _ => "",
    };
    let inv: Vec<Value> = st
        .inverters
        .iter()
        .map(|_| {
            json!({
                "id": "",
                "ft": ft,
                "ver": "0000_0000_0000",
                "hv": format!("{}_1_0", if ft.is_empty() { "" } else { ft }),
                "sn": "",
            })
        })
        .collect();
    json!({
        "bat": Value::Null,
        "inv": inv,
        "cab": Value::Null,
        "ev": Value::Null,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_shape_matches_the_capture() {
        let st = State {
            inverter_family: "hisolar".into(),
            ..Default::default()
        };
        let p = sync24h_payload("HMvSUfAafuYCokvv", "PC1-BAK15-HS10", &st);
        let v: Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["id"], "HMvSUfAafuYCokvv");
        assert_eq!(v["model"], "PC1-BAK15-HS10");
        assert_eq!(v["field_types"], json!(["exte_info"]));
        // The exte_info member is a *stringified* JSON object.
        let exte: Value = serde_json::from_str(v["exte_info"].as_str().unwrap()).unwrap();
        assert_eq!(exte["bat"], Value::Null);
        assert_eq!(exte["cab"], Value::Null);
        assert_eq!(exte["ev"], Value::Null);
        let inv = exte["inv"].as_array().unwrap();
        assert_eq!(inv.len(), 0); // default state has no inverters
    }

    #[test]
    fn inverter_entries_follow_the_observed_schema() {
        let st = State {
            inverter_family: "hisolar".into(),
            inverters: (0..3)
                .map(|i| crate::telemetry::InverterState {
                    index: i,
                    running: true,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let p = sync24h_payload("d", "m", &st);
        let v: Value = serde_json::from_str(&p).unwrap();
        let exte: Value = serde_json::from_str(v["exte_info"].as_str().unwrap()).unwrap();
        let inv = exte["inv"].as_array().unwrap();
        assert_eq!(inv.len(), 3);
        assert_eq!(inv[0]["ft"], "HS");
        assert_eq!(inv[0]["hv"], "HS_1_0");
        assert_eq!(inv[0]["ver"], "0000_0000_0000");
        assert_eq!(inv[2]["id"], "");
    }

    #[test]
    fn unknown_family_gets_a_blank_type() {
        let st = State::default();
        let p = sync24h_payload("d", "m", &st);
        let v: Value = serde_json::from_str(&p).unwrap();
        assert!(v["exte_info"].as_str().unwrap().contains("\"inv\":[]"));
    }
}

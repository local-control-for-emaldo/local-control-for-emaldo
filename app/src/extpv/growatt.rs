// SPDX-License-Identifier: GPL-3.0-only
//
// Growatt input registers (FC04), from "Growatt Inverter Modbus RTU
// Protocol II" V1.13, section 4.2. Powers are 32-bit in 0.1 W and energies
// 32-bit in 0.1 kWh, high word first.
//
// The protocol keeps the same quantities in two places: the first group at 0,
// and a group at 3000 for TL-X / TL-XH. The user does not pick a model; the
// poller finds the map that answers with data. Growatt speaks Modbus RTU on
// RS-485, so a gateway doing Modbus TCP sits in between.

use super::Reading;

/// Where one map keeps each value, as offsets from `start`.
pub struct Map {
    pub start: u16,
    /// Registers to read to cover every offset below.
    pub len: u16,
    pv_power: usize,
    ac_power: usize,
    energy_total: usize,
}

pub const STANDARD: Map = Map {
    start: 0,
    len: 57,
    pv_power: 1,
    ac_power: 35,
    energy_total: 55,
};

pub const TL_X: Map = Map {
    start: 3000,
    len: 53,
    pv_power: 1,
    ac_power: 23,
    energy_total: 51,
};

/// In the order they are tried.
pub const MAPS: [Map; 2] = [STANDARD, TL_X];

/// A request may not follow the previous one sooner (the protocol asks for at
/// least 850 ms).
pub const REQUEST_GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// An inverter that has ever produced has a lifetime total; a map it does not
/// really serve reads as zeros.
pub fn has_data(reading: &Reading) -> bool {
    reading.lifetime_kwh > 0.0
}

/// The state is in the first register of either map; the TL-X map keeps the
/// operating mode in the high byte and the state in the low one.
fn status_name(register: u16) -> String {
    match register & 0x00FF {
        0 => "waiting".into(),
        1 => "producing".into(),
        3 => "fault".into(),
        4 => "updating firmware".into(),
        other => format!("status {other}"),
    }
}

/// A 32-bit value in tenths.
fn tenths(regs: &[u16], at: usize) -> f64 {
    f64::from((u32::from(regs[at]) << 16) | u32::from(regs[at + 1])) / 10.0
}

pub fn decode(map: &Map, regs: &[u16]) -> Result<Reading, String> {
    if regs.len() < usize::from(map.len) {
        return Err("short register block".into());
    }
    Ok(Reading {
        model: "Growatt".to_string(),
        ac_power_w: tenths(regs, map.ac_power),
        dc_power_w: tenths(regs, map.pv_power),
        lifetime_kwh: tenths(regs, map.energy_total),
        status: status_name(regs[0]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registers filled in at the protocol's absolute addresses.
    fn block(map: &Map, values: &[(u16, u16)]) -> Vec<u16> {
        let mut regs = vec![0u16; usize::from(map.len)];
        for &(address, value) in values {
            regs[usize::from(address - map.start)] = value;
        }
        regs
    }

    #[test]
    fn decodes_the_standard_map() {
        // status, Ppv 1-2, Pac 35-36, Eac total 55-56
        let regs = block(
            &STANDARD,
            &[(0, 1), (1, 1), (2, 4464), (36, 65000), (55, 2), (56, 5)],
        );
        let r = decode(&STANDARD, &regs).unwrap();
        assert_eq!((r.dc_power_w, r.ac_power_w), (7000.0, 6500.0));
        assert_eq!(r.lifetime_kwh, 13107.7);
        assert_eq!(r.status, "producing");
    }

    #[test]
    fn decodes_the_tl_x_map() {
        // status (mode 5, state 1), Ppv 3001-3002, Pac 3023-3024, Eac total 3051-3052
        let regs = block(
            &TL_X,
            &[(3000, 0x0501), (3002, 31000), (3024, 30000), (3052, 12345)],
        );
        let r = decode(&TL_X, &regs).unwrap();
        assert_eq!((r.dc_power_w, r.ac_power_w), (3100.0, 3000.0));
        assert_eq!(r.lifetime_kwh, 1234.5);
        assert_eq!(r.status, "producing");
    }

    #[test]
    fn names_states_and_refuses_a_short_block() {
        assert_eq!(status_name(0x0300), "waiting");
        assert_eq!(status_name(3), "fault");
        assert_eq!(status_name(9), "status 9");
        assert!(decode(&STANDARD, &[0; 10]).is_err());
    }
}

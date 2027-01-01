// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm

use crate::serial::SerialPort;
use serde::Serialize;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

pub const SLAVE: u8 = 1;
pub const FC_READ_HOLDING: u8 = 0x03;
pub const FC_READ_INPUT: u8 = 0x04;
pub const FC_WRITE_MULTIPLE: u8 = 0x10;
pub const REC_STATE: u8 = 0x0A;
pub const STATE_READY: u8 = 0x02;
pub const REC_STATUS_BLOCK: u8 = 0x06;
pub const REC_ERROR: u8 = 0x09;
// Confirmed on the real gun (2026-12-08): 0x34 returns the firmware version
// ("V2.2.4.240311") and 0x35 the serial number ("V1205203_2346").
pub const REC_FIRMWARE: u8 = 0x34;
pub const REC_SERIAL: u8 = 0x35;
pub const REC_MEASUREMENTS: [u8; 6] = [0x00, 0x03, 0x01, 0x04, 0x02, 0x05];
pub const REG_START: u8 = 0x30;
pub const REG_STOP: u8 = 0x31;
pub const REG_MAX_CURRENT: u8 = 0x32;
pub const MIN_CURRENT_A: u8 = 6;
pub const MAX_CURRENT_A: u8 = 16;
const TEXT_RECORD_LEN: usize = 13;

#[derive(Debug, Clone, PartialEq)]
pub enum EvError {
    Io(String),
    Timeout,
    Exception(u8),
    BadLength,
    CurrentOutOfRange(u8),
    UnexpectedState(u8),
}

impl std::fmt::Display for EvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EvError::Io(e) => write!(f, "io: {e}"),
            EvError::Timeout => write!(f, "timeout"),
            EvError::Exception(c) => write!(f, "gun exception 0x{c:02x}"),
            EvError::BadLength => write!(f, "bad response length"),
            EvError::CurrentOutOfRange(a) => {
                write!(
                    f,
                    "current {a} A outside {MIN_CURRENT_A}..{MAX_CURRENT_A} A"
                )
            }
            EvError::UnexpectedState(s) => {
                write!(f, "gun state 0x{s:02x}, expected 0x{STATE_READY:02x}")
            }
        }
    }
}

pub fn crc_hi_first(data: &[u8]) -> [u8; 2] {
    let [lo, hi] = crate::modbus::crc16(data);
    [hi, lo]
}

pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut f = payload.to_vec();
    f.extend_from_slice(&crc_hi_first(payload));
    f
}

pub fn read_record(rec: u8) -> Vec<u8> {
    frame(&[SLAVE, FC_READ_INPUT, 0x00, rec])
}

pub fn read_max_current() -> Vec<u8> {
    frame(&[SLAVE, FC_READ_HOLDING, 0x00, REG_MAX_CURRENT, 0x00, 0x00])
}

pub fn set_max_current(amps: u8) -> Result<Vec<u8>, EvError> {
    if !(MIN_CURRENT_A..=MAX_CURRENT_A).contains(&amps) {
        return Err(EvError::CurrentOutOfRange(amps));
    }
    Ok(frame(&[
        SLAVE,
        FC_READ_HOLDING,
        0x00,
        REG_MAX_CURRENT,
        0x01,
        amps,
    ]))
}

pub fn start_charging() -> Vec<u8> {
    frame(&[SLAVE, FC_WRITE_MULTIPLE, 0x00, REG_START, 0x00, 0x01])
}

pub fn stop_charging() -> Vec<u8> {
    frame(&[SLAVE, FC_WRITE_MULTIPLE, 0x00, REG_STOP, 0x00, 0x01])
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub fc: u8,
    pub data: Vec<u8>,
}

fn crc_ok(f: &[u8]) -> bool {
    f.len() >= 2 && f[f.len() - 2..] == crc_hi_first(&f[..f.len() - 2])
}

fn is_write(req: &[u8]) -> bool {
    match req.get(1).copied() {
        Some(FC_WRITE_MULTIPLE) => true,
        Some(FC_READ_HOLDING) => req.get(4) == Some(&1),
        _ => false,
    }
}

pub fn parse_response(buf: &[u8], req: &[u8]) -> Result<(Response, usize), EvError> {
    let fc = *req.get(1).ok_or(EvError::BadLength)?;
    let write = is_write(req);
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] != SLAVE || (buf[i + 1] != fc && buf[i + 1] != fc | 0x80) {
            i += 1;
            continue;
        }
        let Some(count) = buf.get(i + 2) else {
            return Err(EvError::Timeout);
        };
        let len = if buf[i + 1] == fc | 0x80 {
            5
        } else if write && *count == 0 {
            8
        } else {
            *count as usize + 5
        };
        if i + len > buf.len() {
            return Err(EvError::Timeout);
        }
        let f = &buf[i..i + len];
        if !crc_ok(f) {
            i += 1;
            continue;
        }
        if f[1] == fc | 0x80 {
            return match f.get(2) {
                Some(c) => Err(EvError::Exception(*c)),
                None => Err(EvError::BadLength),
            };
        }
        let data = f[3..f.len() - 2].to_vec();
        return Ok((Response { fc: f[1], data }, i + len));
    }
    Err(EvError::Timeout)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Identity {
    pub serial: String,
    pub version: String,
}

pub fn decode_text_record(data: &[u8]) -> Option<String> {
    if data.len() < TEXT_RECORD_LEN {
        return None;
    }
    let bytes: Vec<u8> = data[..TEXT_RECORD_LEN]
        .iter()
        .copied()
        .take_while(|b| *b != 0x0D && *b != 0x00)
        .collect();
    Some(String::from_utf8_lossy(&bytes).trim().to_string())
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct GunStatus {
    pub state: u8,
    pub status_block: Vec<u8>,
    pub measurements: [[u8; 4]; 6],
    /// True when the six measurement records were actually read. On an idle
    /// gun (cable in, no car) the charger answers state/max-current/error but
    /// is not asked the measurement records, so they stay all-zero here.
    pub measurements_valid: bool,
    pub error_word: [u8; 2],
    pub max_current_raw: u8,
}

impl GunStatus {
    /// Build a status from the always-answered records (state, max current,
    /// error). Block and measurements are optional: the real gun only serves
    /// them once a session is active.
    pub fn from_core(
        state: &Response,
        max_current: &Response,
        error: &Response,
        block: Option<&Response>,
        measurements: Option<[&Response; 6]>,
    ) -> Result<GunStatus, EvError> {
        let state = state.data.first().copied().unwrap_or(0);
        let max_current_raw = *max_current.data.first().ok_or(EvError::BadLength)?;
        // The real gun answers the error record with a single data byte
        // (`01 04 01 00`); keep the field two bytes wide, zero-padded.
        let error_word = {
            let mut w = [0u8; 2];
            for (dst, src) in w.iter_mut().zip(error.data.iter()) {
                *dst = *src;
            }
            w
        };
        let status_block = block.map(|b| b.data.clone()).unwrap_or_default();
        let mut meas = [[0u8; 4]; 6];
        let mut measurements_valid = false;
        if let Some(rs) = measurements {
            for (slot, resp) in meas.iter_mut().zip(rs) {
                let d: [u8; 4] = resp
                    .data
                    .first_chunk::<4>()
                    .copied()
                    .ok_or(EvError::BadLength)?;
                *slot = d;
            }
            measurements_valid = true;
        }
        Ok(GunStatus {
            state,
            status_block,
            measurements: meas,
            measurements_valid,
            error_word,
            max_current_raw,
        })
    }

    /// True when the gun reports the "ready/active" state the vendor app needs
    /// before it will start a charging session. The idle gun reports 0x00.
    pub fn is_ready(&self) -> bool {
        self.state == STATE_READY
    }

    pub fn max_current_a(&self) -> Option<u8> {
        (MIN_CURRENT_A..=MAX_CURRENT_A)
            .contains(&self.max_current_raw)
            .then_some(self.max_current_raw)
    }

    /// Per-phase voltage and current from the measurement records, in the
    /// order L1..L3. All zeros until the records have been read; a phase with
    /// implausible values reports 0 so a bad read never steers the fuse
    /// guard or the load calc.
    pub fn phase_vi(&self) -> ([f64; 3], [f64; 3]) {
        if !self.measurements_valid {
            return ([0.0; 3], [0.0; 3]);
        }
        let f = |r: [u8; 4]| f32::from_be_bytes(r) as f64;
        let m = &self.measurements;
        let mut vi = ([0.0; 3], [0.0; 3]);
        for phase in 0..3 {
            let (v, i) = (f(m[phase * 2]), f(m[phase * 2 + 1]));
            if v.is_finite()
                && i.is_finite()
                && (0.0..=400.0).contains(&v)
                && (0.0..=80.0).contains(&i)
            {
                vi.0[phase] = v;
                vi.1[phase] = i;
            }
        }
        vi
    }

    /// Charging power from the measurement records. Records alternate phase
    /// voltage/current (`0x00`=V1, `0x01`=I1, `0x02`=V2, `0x03`=I2, `0x04`=V3,
    /// `0x05`=I3), each a big-endian IEEE-754 f32 (confirmed 2026-12-08:
    /// ~228 V, ~6 A/phase). Returns `None` until the records have been read.
    pub fn power_w(&self) -> Option<f64> {
        if !self.measurements_valid {
            return None;
        }
        let (volts, amps) = self.phase_vi();
        Some((0..3).map(|p| volts[p] * amps[p]).sum())
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Reading {
    pub at: u64,
    pub online: bool,
    pub identity: Option<Identity>,
    pub status: Option<GunStatus>,
    pub error: Option<String>,
}

pub struct PortLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

impl PortLock {
    pub fn acquire(state_dir: &std::path::Path, timeout: Duration) -> Result<PortLock, String> {
        let path = state_dir.join("ev-gun.lock");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(PortLock { file });
            }
            if Instant::now() >= deadline {
                return Err("ev gun port is busy".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

pub struct EvGun {
    port: SerialPort,
    timeout: Duration,
}

/// Error text used when a bounded read is cancelled by its `abort` predicate.
const READ_ABORT_ERROR: &str = "aborted: water protection hold";

/// Internal outcome of a transaction that can also be cancelled or cut off by
/// an overall wall-clock deadline. `Ev` carries ordinary protocol/I/O failures;
/// cancellation and deadline expiry are distinct so best-effort status records
/// never swallow them and continue polling a charger during a water alarm.
#[derive(Debug)]
enum TxFailure {
    Ev(EvError),
    Aborted,
    Deadline,
}

impl From<EvError> for TxFailure {
    fn from(e: EvError) -> Self {
        TxFailure::Ev(e)
    }
}

impl TxFailure {
    fn into_legacy(self) -> EvError {
        match self {
            TxFailure::Ev(e) => e,
            // Legacy callers pass no overall deadline and an always-false abort
            // closure, so neither variant is reachable from those paths.
            TxFailure::Aborted | TxFailure::Deadline => EvError::Timeout,
        }
    }
}

fn read_gate(deadline: Option<Instant>, abort: &dyn Fn() -> bool) -> Result<(), TxFailure> {
    if abort() {
        return Err(TxFailure::Aborted);
    }
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Err(TxFailure::Deadline);
    }
    Ok(())
}

impl EvGun {
    pub fn open(port: &str, baud: u32, timeout: Duration) -> Result<EvGun, String> {
        Ok(EvGun {
            port: crate::rs485::open_raw(port, baud)?,
            timeout,
        })
    }

    fn transact(&mut self, req: &[u8]) -> Result<Response, EvError> {
        self.transact_with(req, None, &|| false)
            .map_err(TxFailure::into_legacy)
    }

    /// One request/response exchange whose every blocking read slice is capped
    /// both by `self.timeout` (per transaction, starting after TX drain, matching
    /// legacy `transact`) and by the overall `deadline`, if given.
    ///
    /// `abort` is checked before the inter-frame delay, immediately before the
    /// request write, after TX drain, and before and after every `read_timeout`
    /// slice. Partial/garbled replies therefore cannot spin past either limit,
    /// and a cancelled read never writes another request frame after `abort()`.
    fn transact_with(
        &mut self,
        req: &[u8],
        deadline: Option<Instant>,
        abort: &dyn Fn() -> bool,
    ) -> Result<Response, TxFailure> {
        read_gate(deadline, abort)?;
        let mut gap = crate::modbus::frame_gap();
        if let Some(d) = deadline {
            gap = gap.min(d.saturating_duration_since(Instant::now()));
        }
        if !gap.is_zero() {
            std::thread::sleep(gap);
        }
        read_gate(deadline, abort)?;
        self.port.flush_rx();
        read_gate(deadline, abort)?;
        self.port.write_all(req).map_err(EvError::Io)?;
        if !self.port.drain_tx() {
            return Err(EvError::Io("tx did not drain".into()).into());
        }
        read_gate(deadline, abort)?;
        let tx_deadline = Instant::now() + self.timeout;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 128];
        loop {
            read_gate(deadline, abort)?;
            let now = Instant::now();
            let mut left = tx_deadline.saturating_duration_since(now);
            if left.is_zero() {
                return Err(EvError::Timeout.into());
            }
            if let Some(d) = deadline {
                left = left.min(d.saturating_duration_since(now));
                if left.is_zero() {
                    return Err(TxFailure::Deadline);
                }
            }
            // Bounded reads poll in short slices so `abort()` interrupts an
            // unanswered or partially-answered transaction promptly. Legacy
            // callers keep their exact 200 ms slice cadence.
            let max_slice = if deadline.is_some() {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(200)
            };
            let wait = left.min(max_slice);
            let n = match self.port.read_timeout(&mut chunk, wait) {
                Ok(n) => n,
                Err(e) if e == "timeout" => 0,
                Err(e) => return Err(EvError::Io(e).into()),
            };
            read_gate(deadline, abort)?;
            buf.extend_from_slice(&chunk[..n]);
            match parse_response(&buf, req) {
                Ok((resp, _)) => return Ok(resp),
                Err(EvError::Timeout) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn read_identity(&mut self) -> Result<Identity, EvError> {
        self.read_identity_with(None, &|| false)
            .map_err(TxFailure::into_legacy)
    }

    fn read_identity_with(
        &mut self,
        deadline: Option<Instant>,
        abort: &dyn Fn() -> bool,
    ) -> Result<Identity, TxFailure> {
        let firmware = self.transact_with(&read_record(REC_FIRMWARE), deadline, abort)?;
        let serial = self.transact_with(&read_record(REC_SERIAL), deadline, abort)?;
        Ok(Identity {
            serial: decode_text_record(&serial.data).ok_or(EvError::BadLength)?,
            version: decode_text_record(&firmware.data).ok_or(EvError::BadLength)?,
        })
    }

    pub fn read_status(&mut self) -> Result<GunStatus, EvError> {
        self.read_status_with(None, &|| false)
            .map_err(TxFailure::into_legacy)
    }

    fn read_status_with(
        &mut self,
        deadline: Option<Instant>,
        abort: &dyn Fn() -> bool,
    ) -> Result<GunStatus, TxFailure> {
        let state = self.transact_with(&read_record(REC_STATE), deadline, abort)?;
        let max_current = self.transact_with(&read_max_current(), deadline, abort)?;
        let error = self.transact_with(&read_record(REC_ERROR), deadline, abort)?;
        // Block and measurement records are only served once a session is
        // active; on an idle gun they time out. Read them best-effort so a
        // healthy idle charger still yields a status — but never swallow an
        // abort or overall deadline into another serial transaction.
        let block = match self.transact_with(&read_record(REC_STATUS_BLOCK), deadline, abort) {
            Ok(b) => Some(b),
            Err(TxFailure::Ev(_)) => None,
            Err(cancel) => return Err(cancel),
        };
        let mut measurements: Option<[&Response; 6]> = None;
        let mut meas_buf: Vec<Response> = Vec::with_capacity(6);
        let mut all = true;
        for rec in REC_MEASUREMENTS {
            match self.transact_with(&read_record(rec), deadline, abort) {
                Ok(r) => meas_buf.push(r),
                Err(TxFailure::Ev(_)) => {
                    all = false;
                    break;
                }
                Err(cancel) => return Err(cancel),
            }
        }
        if all && meas_buf.len() == 6 {
            let refs: [&Response; 6] = std::array::from_fn(|i| &meas_buf[i]);
            measurements = Some(refs);
        }
        GunStatus::from_core(&state, &max_current, &error, block.as_ref(), measurements)
            .map_err(TxFailure::Ev)
    }

    pub fn set_max_current(&mut self, amps: u8) -> Result<Response, EvError> {
        self.transact(&set_max_current(amps)?)
    }

    pub fn start_charging(&mut self) -> Result<Response, EvError> {
        let resp = self.transact(&start_charging())?;
        // An 8-byte write reply whose data is all 0xff means the gun refused
        // (same failure marker the vendor parser checks for start).
        if resp.data.iter().all(|b| *b == 0xff) {
            return Err(EvError::UnexpectedState(0xff));
        }
        Ok(resp)
    }

    pub fn stop_charging(&mut self) -> Result<Response, EvError> {
        // A stop answered with 0xff (not charging / already idle) is the state
        // we want, so it is not an error here.
        self.transact(&stop_charging())
    }
}

/// Best-effort full gun read with the exact historical non-gated behavior and
/// per-transaction timeout semantics (no overall deadline, `abort` always
/// false) for non-safety callers such as the CLI `--ev-probe` diagnostic.
pub fn read_once(port: &str, baud: u32, timeout: Duration) -> Reading {
    let mut r = Reading {
        at: crate::telemetry::now_unix(),
        ..Default::default()
    };
    let mut gun = match EvGun::open(port, baud, timeout) {
        Ok(g) => g,
        Err(e) => {
            r.error = Some(format!("open: {e}"));
            return r;
        }
    };
    match gun.read_identity() {
        Ok(id) => r.identity = Some(id),
        Err(e) => {
            r.error = Some(e.to_string());
            return r;
        }
    }
    match gun.read_status() {
        Ok(s) => {
            r.online = true;
            r.status = Some(s);
        }
        Err(e) => r.error = Some(e.to_string()),
    }
    r
}

/// Bounded, cancellable `read_once` for safety-critical callers.
///
/// - Never opens the serial port and writes zero bytes if `abort()` is already
///   true (or `deadline` has already passed) on entry, or if `abort()` becomes
///   true immediately after open.
/// - Uses `per_tx_timeout` per transaction (response budget after TX drain) and
///   caps every blocking read slice by both that budget and `deadline`.
/// - Checks `abort()` and `deadline` before every transaction (including inside
///   best-effort block/measurement loops) and between read slices within a
///   transaction.
///
/// Result semantics on cancellation: `online` is always `false` and `error` is
/// `Some("aborted: water protection hold")`; `status` is left `None` (never a
/// partial group), while `identity` is retained only if the complete two-record
/// identity group finished before cancellation. On deadline expiry (without
/// abort) `error` is `"timeout"` with the same complete-group field rule. Normal
/// success and non-cancellation failures keep `read_once`'s exact semantics.
pub fn read_once_until(
    port: &str,
    baud: u32,
    per_tx_timeout: Duration,
    deadline: Instant,
    abort: &dyn Fn() -> bool,
) -> Reading {
    let mut r = Reading {
        at: crate::telemetry::now_unix(),
        ..Default::default()
    };
    let overall = Some(deadline);
    if let Err(e) = read_gate(overall, abort) {
        r.error = Some(match e {
            TxFailure::Aborted => READ_ABORT_ERROR.into(),
            _ => EvError::Timeout.to_string(),
        });
        return r;
    }
    let mut gun = match EvGun::open(port, baud, per_tx_timeout) {
        Ok(g) => g,
        Err(e) => {
            r.error = Some(format!("open: {e}"));
            return r;
        }
    };
    if let Err(e) = read_gate(overall, abort) {
        r.error = Some(match e {
            TxFailure::Aborted => READ_ABORT_ERROR.into(),
            _ => EvError::Timeout.to_string(),
        });
        return r;
    }
    match gun.read_identity_with(overall, abort) {
        Ok(id) => r.identity = Some(id),
        Err(TxFailure::Aborted) => {
            r.error = Some(READ_ABORT_ERROR.into());
            return r;
        }
        Err(TxFailure::Deadline) => {
            r.error = Some(EvError::Timeout.to_string());
            return r;
        }
        Err(TxFailure::Ev(e)) => {
            r.error = Some(e.to_string());
            return r;
        }
    }
    match gun.read_status_with(overall, abort) {
        Ok(s) if !abort() => {
            r.online = true;
            r.status = Some(s);
        }
        Ok(_) => r.error = Some(READ_ABORT_ERROR.into()),
        Err(TxFailure::Aborted) => r.error = Some(READ_ABORT_ERROR.into()),
        Err(TxFailure::Deadline) => r.error = Some(EvError::Timeout.to_string()),
        Err(TxFailure::Ev(e)) => r.error = Some(e.to_string()),
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn crc_is_the_modbus_value_high_byte_first() {
        let body = [0x01u8, 0x03, 0x0f, 0xa4, 0x00, 0x01];
        assert_eq!(crate::modbus::crc16(&body), [0xc6, 0xfd]);
        assert_eq!(crc_hi_first(&body), [0xfd, 0xc6]);
    }

    #[test]
    fn requests_match_the_frames_seen_from_the_vendor_app() {
        assert_eq!(read_record(REC_FIRMWARE), hex("01 04 00 34 ce 41"));
        assert_eq!(read_record(REC_SERIAL), hex("01 04 00 35 0e 80"));
        assert_eq!(read_record(REC_STATE), hex("01 04 00 0a 1e c0"));
        assert_eq!(read_record(REC_STATUS_BLOCK), hex("01 04 00 06 1b c0"));
        assert_eq!(read_record(REC_ERROR), hex("01 04 00 09 1f 80"));
        assert_eq!(read_max_current(), hex("01 03 00 32 00 00 05 e4"));
        assert_eq!(read_max_current().len(), 8);
        assert_eq!(set_max_current(16).unwrap(), hex("01 03 00 32 01 10 59 e4"));
        assert_eq!(set_max_current(6).unwrap()[5], 6);
        assert_eq!(start_charging(), hex("01 10 00 30 00 01 c6 01"));
        assert_eq!(stop_charging(), hex("01 10 00 31 00 01 06 50"));
    }

    #[test]
    fn current_is_limited_to_the_vendor_range() {
        assert_eq!(set_max_current(5), Err(EvError::CurrentOutOfRange(5)));
        assert_eq!(set_max_current(17), Err(EvError::CurrentOutOfRange(17)));
        assert!(set_max_current(6).is_ok());
        assert!(set_max_current(16).is_ok());
    }

    #[test]
    fn response_is_framed_by_its_byte_count() {
        let req = read_record(REC_SERIAL);
        let mut resp = vec![1, 0x04, 3, 0xaa, 0xbb, 0xcc];
        resp.extend_from_slice(&crc_hi_first(&resp));
        let (r, used) = parse_response(&resp, &req).unwrap();
        assert_eq!(r.data, [0xaa, 0xbb, 0xcc]);
        assert_eq!(used, resp.len());
    }

    #[test]
    fn garbage_and_a_bad_frame_in_front_are_skipped() {
        let req = read_record(REC_STATE);
        let mut good = vec![1, 0x04, 1, 0x02];
        good.extend_from_slice(&crc_hi_first(&good));
        let mut buf = vec![0x00, 0x01, 0x04];
        buf.extend_from_slice(&[1, 0x04, 1, 0x02, 0x00, 0x00]);
        buf.extend_from_slice(&good);
        let (r, used) = parse_response(&buf, &req).unwrap();
        assert_eq!(r.data, [0x02]);
        assert_eq!(used, buf.len());
    }

    #[test]
    fn incomplete_frame_is_not_an_answer_yet() {
        let req = read_record(REC_FIRMWARE);
        assert_eq!(parse_response(&[1, 0x04], &req), Err(EvError::Timeout));
        assert_eq!(parse_response(&[1, 0x04, 13], &req), Err(EvError::Timeout));
    }

    #[test]
    fn exception_is_reported() {
        let req = read_record(REC_STATE);
        let mut resp = vec![1, 0x84, 2];
        resp.extend_from_slice(&crc_hi_first(&resp));
        assert_eq!(parse_response(&resp, &req), Err(EvError::Exception(2)));
    }

    #[test]
    fn write_requests_accept_an_eight_byte_reply() {
        let req = start_charging();
        let reply = req.clone();
        let (r, used) = parse_response(&reply, &req).unwrap();
        assert_eq!(used, 8);
        assert_eq!(r.data, [0x30, 0x00, 0x01]);
        let req = set_max_current(10).unwrap();
        let (r, _) = parse_response(&req, &req).unwrap();
        assert_eq!(r.data, [0x32, 0x01, 10]);
        let req = read_max_current();
        let mut reply = vec![1, 0x03, 1, 0x10];
        reply.extend_from_slice(&crc_hi_first(&reply));
        let (r, used) = parse_response(&reply, &req).unwrap();
        assert_eq!(r.data, [0x10]);
        assert_eq!(used, 6);
    }

    #[test]
    fn text_record_stops_at_carriage_return() {
        let mut d = b"EMALDOEV0001\r".to_vec();
        d.extend_from_slice(&[0, 0]);
        assert_eq!(decode_text_record(&d).as_deref(), Some("EMALDOEV0001"));
        assert_eq!(decode_text_record(b"short"), None);
    }

    fn resp(fc: u8, data: &[u8]) -> Response {
        Response {
            fc,
            data: data.to_vec(),
        }
    }

    #[test]
    fn idle_status_is_accepted_without_block_or_measurements() {
        // The real gun, cable in and no car, answers state 0x00, max current
        // 16 A and error 0x00, but is not asked the block/measurement records.
        let state = resp(0x04, &[0x00]);
        let max = resp(0x03, &[0x10]);
        let err = resp(0x04, &[0x00]);
        let s = GunStatus::from_core(&state, &max, &err, None, None).unwrap();
        assert_eq!(s.state, 0x00);
        assert!(!s.is_ready());
        assert!(!s.measurements_valid);
        assert_eq!(s.status_block, Vec::<u8>::new());
        assert_eq!(s.error_word, [0, 0]);
        assert_eq!(s.max_current_a(), Some(16));
    }

    #[test]
    fn active_status_carries_block_and_measurements() {
        let state = resp(0x04, &[0x02]);
        let block = resp(0x04, &[1, 0, 0, 0]);
        let m = resp(0x04, &[1, 2, 3, 4]);
        let max = resp(0x03, &[0x10]);
        let err = resp(0x04, &[0, 1]);
        let ok = GunStatus::from_core(&state, &max, &err, Some(&block), Some([&m; 6])).unwrap();
        assert_eq!(ok.state, 0x02);
        assert!(ok.is_ready());
        assert!(ok.measurements_valid);
        assert_eq!(ok.measurements[0], [1, 2, 3, 4]);
        assert_eq!(ok.error_word, [0, 1]);
        assert_eq!(ok.max_current_a(), Some(16));
        let short = resp(0x04, &[1, 2]);
        assert_eq!(
            GunStatus::from_core(
                &state,
                &max,
                &err,
                Some(&block),
                Some([&m, &m, &short, &m, &m, &m])
            ),
            Err(EvError::BadLength)
        );
    }

    #[test]
    fn real_capture_handshake_and_idle_replies_decode() {
        // Byte-for-byte replies from the 2026-12-08 real-unit capture.
        let fw = hex("01 04 0d 56 32 2e 32 2e 34 2e 32 34 30 33 31 31 7b be");
        let sn = hex("01 04 0d 56 31 32 30 35 32 30 33 5f 32 33 34 36 cc d7");
        let req_fw = read_record(REC_FIRMWARE);
        let req_sn = read_record(REC_SERIAL);
        let (fw_resp, _) = parse_response(&fw, &req_fw).unwrap();
        let (sn_resp, _) = parse_response(&sn, &req_sn).unwrap();
        assert_eq!(
            decode_text_record(&fw_resp.data).as_deref(),
            Some("V2.2.4.240311")
        );
        assert_eq!(
            decode_text_record(&sn_resp.data).as_deref(),
            Some("V1205203_2346")
        );
        let (state, _) =
            parse_response(&hex("01 04 01 00 89 41"), &read_record(REC_STATE)).unwrap();
        let (max, _) = parse_response(&hex("01 03 01 10 84 f1"), &read_max_current()).unwrap();
        let (err, _) = parse_response(&hex("01 04 01 00 89 41"), &read_record(REC_ERROR)).unwrap();
        let s = GunStatus::from_core(&state, &max, &err, None, None).unwrap();
        assert_eq!(s.state, 0x00);
        assert_eq!(s.max_current_a(), Some(16));
        assert_eq!(s.power_w(), None);
    }

    #[test]
    fn charging_power_from_the_decoded_measurement_records() {
        // Real charged sample: V1=228.5 I1=5.95 V2=228.4 I2=5.83 V3=228.4 I3=5.86.
        let r = |be: [u8; 4]| resp(0x04, &be);
        let mv = resp(0x04, &[67, 100, 125, 124]);
        let mi1 = resp(0x04, &[64, 190, 108, 175]);
        let mi2 = resp(0x04, &[64, 186, 106, 9]);
        let mi3 = resp(0x04, &[64, 187, 103, 124]);
        let mv2 = resp(0x04, &[67, 100, 100, 88]);
        let mv3 = resp(0x04, &[67, 100, 106, 40]);
        let state = resp(0x04, &[0x02]);
        let max = resp(0x03, &[0x06]);
        let err = resp(0x04, &[0x00]);
        let _ = r;
        let s = GunStatus::from_core(
            &state,
            &max,
            &err,
            None,
            Some([&mv, &mi1, &mv2, &mi2, &mv3, &mi3]),
        )
        .unwrap();
        let p = s.power_w().unwrap();
        assert!((p - 4028.0).abs() < 10.0, "power {p} ~ 4.0 kW");
    }

    fn open_pty() -> (std::fs::File, String) {
        crate::ptytest::open_pty()
    }

    fn pull(m: &mut std::fs::File, rest: &mut Vec<u8>, want: usize) -> bool {
        use std::io::Read;
        while rest.len() < want {
            let mut b = [0u8; 32];
            match m.read(&mut b) {
                Ok(0) | Err(_) => return false,
                Ok(n) => rest.extend_from_slice(&b[..n]),
            }
        }
        true
    }

    fn fake_gun(master: std::fs::File, seen: std::sync::mpsc::Sender<Vec<u8>>) {
        use std::io::Write;
        let (mut m, mut rest) = (master, Vec::<u8>::new());
        while pull(&mut m, &mut rest, 6) {
            let write =
                rest[1] == FC_WRITE_MULTIPLE || (rest[1] == FC_READ_HOLDING && rest[4] == 1);
            let want = if rest[1] == FC_READ_INPUT { 6 } else { 8 };
            if !pull(&mut m, &mut rest, want) {
                return;
            }
            let req: Vec<u8> = rest.drain(..want).collect();
            seen.send(req.clone()).ok();
            let body = match req[3] {
                REC_SERIAL => vec![
                    1, 0x04, 13, b'E', b'V', b'0', b'0', b'0', b'1', 0x0d, 0, 0, 0, 0, 0, 0,
                ],
                REC_FIRMWARE => vec![
                    1, 0x04, 13, b'V', b'1', b'.', b'0', 0x0d, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
                REC_STATE => vec![1, 0x04, 1, 0x02],
                _ if write => req[..6].to_vec(),
                _ => vec![1, req[1], 4, 0, 0, 0, 0],
            };
            let mut reply = body.clone();
            reply.extend_from_slice(&crc_hi_first(&body));
            m.write_all(&reply).unwrap();
        }
    }

    #[test]
    fn exchanges_with_a_gun_on_a_pty() {
        let (master, path) = open_pty();
        let (tx, rx) = std::sync::mpsc::channel();
        let ack = std::sync::mpsc::channel();
        let (ack_tx, ack_rx) = ack;
        let _ = std::thread::Builder::new()
            .name("fake gun".into())
            .spawn(move || {
                fake_gun(master, tx);
                ack_tx.send(()).ok();
            });
        let mut gun = EvGun::open(&path, 9600, Duration::from_millis(1500)).unwrap();
        let id = gun.read_identity().unwrap();
        assert_eq!(id.serial, "EV0001");
        assert_eq!(id.version, "V1.0");
        let status = gun.read_status().unwrap();
        assert_eq!(status.state, 0x02);
        assert_eq!(status.max_current_a(), None);
        let reply = gun.start_charging().unwrap();
        assert_eq!(reply.data, [0x30, 0x00, 0x01]);
        drop(gun);
        let _ = ack_rx.recv_timeout(Duration::from_secs(5));
        let seen: Vec<Vec<u8>> = rx.try_iter().collect();
        assert_eq!(seen[0], hex("01 04 00 34 ce 41"));
        assert_eq!(seen[1], hex("01 04 00 35 0e 80"));
        assert_eq!(seen.last().unwrap(), &hex("01 10 00 30 00 01 c6 01"));
    }

    type RequestLog = std::sync::Arc<std::sync::Mutex<Vec<(Instant, Vec<u8>)>>>;

    struct ScriptedGunServer {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        requests: RequestLog,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ScriptedGunServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn script_frame(fc: u8, data: &[u8]) -> Vec<u8> {
        let mut body = vec![SLAVE, fc, data.len() as u8];
        body.extend_from_slice(data);
        body.extend_from_slice(&crc_hi_first(&body));
        body
    }

    fn full_gun_reply(req: &[u8]) -> Option<Vec<u8>> {
        let write =
            req[1] == FC_WRITE_MULTIPLE || (req[1] == FC_READ_HOLDING && req.get(4) == Some(&1));
        if write {
            return Some(req.to_vec());
        }
        if req[1] == FC_READ_HOLDING {
            return Some(script_frame(FC_READ_HOLDING, &[0x10]));
        }
        match req[3] {
            REC_FIRMWARE => {
                let mut d = b"V1.0\r".to_vec();
                d.resize(13, 0);
                Some(script_frame(FC_READ_INPUT, &d))
            }
            REC_SERIAL => {
                let mut d = b"EV0001\r".to_vec();
                d.resize(13, 0);
                Some(script_frame(FC_READ_INPUT, &d))
            }
            REC_STATE => Some(script_frame(FC_READ_INPUT, &[0x02])),
            REC_ERROR => Some(script_frame(FC_READ_INPUT, &[0x00])),
            REC_STATUS_BLOCK => Some(script_frame(FC_READ_INPUT, &[0, 0, 0, 0])),
            r if REC_MEASUREMENTS.contains(&r) => Some(script_frame(FC_READ_INPUT, &[0, 0, 0, 0])),
            _ => None,
        }
    }

    /// Poll-driven PTY Modbus script server. Keeps its own slave fd open so the
    /// master never sees hangup between client opens; records request arrival
    /// instants and replies with `script` (None = stay silent).
    fn spawn_scripted_gun<F>(script: F) -> (ScriptedGunServer, String)
    where
        F: Fn(&[u8]) -> Option<Vec<u8>> + Send + 'static,
    {
        use std::io::{Read, Write};
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        use std::sync::{Arc, Mutex};

        let (mut master, path) = open_pty();
        let keepalive = crate::serial::SerialPort::open(&path, 9600).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests: RequestLog = Arc::new(Mutex::new(Vec::<(Instant, Vec<u8>)>::new()));
        let (s_stop, s_req) = (stop.clone(), requests.clone());
        let handle = std::thread::spawn(move || {
            let _keepalive = keepalive;
            let mut pending = Vec::<u8>::new();
            while !s_stop.load(SeqCst) {
                let mut pfd = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 10) };
                if rc <= 0 || pfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                let mut buf = [0u8; 256];
                match master.read(&mut buf) {
                    Ok(n) if n > 0 => pending.extend_from_slice(&buf[..n]),
                    _ => continue,
                }
                while pending.len() >= 6 {
                    let want = if pending[1] == FC_READ_INPUT { 6 } else { 8 };
                    if pending.len() < want {
                        break;
                    }
                    let req: Vec<u8> = pending.drain(..want).collect();
                    s_req.lock().unwrap().push((Instant::now(), req.clone()));
                    if let Some(reply) = script(&req) {
                        if master.write_all(&reply).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        (
            ScriptedGunServer {
                stop,
                requests,
                handle: Some(handle),
            },
            path,
        )
    }

    #[test]
    fn read_once_until_pre_aborted_does_no_serial_io() {
        use std::os::unix::io::AsRawFd;
        let (master, path) = open_pty();
        let t0 = Instant::now();
        let r = read_once_until(
            &path,
            9600,
            Duration::from_millis(200),
            t0 + Duration::from_secs(5),
            &|| true,
        );
        let elapsed = t0.elapsed();
        assert!(elapsed < Duration::from_millis(100), "took {elapsed:?}");
        assert!(!r.online);
        assert!(r.identity.is_none() && r.status.is_none());
        assert_eq!(r.error.as_deref(), Some("aborted: water protection hold"));

        let mut pfd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let _ = unsafe { libc::poll(&mut pfd, 1, 30) };
        assert_eq!(pfd.revents & libc::POLLIN, 0, "bytes written on PTY master");
    }

    #[test]
    fn read_once_until_abort_after_400ms_stops_further_transactions() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        use std::sync::{Arc, Mutex};
        // Answer identity and core status, then go silent on block/measurements
        // so the read is still working through status transactions at 400 ms.
        let (srv, path) = spawn_scripted_gun(|req| {
            if req[1] == FC_READ_INPUT
                && (req[3] == REC_STATUS_BLOCK || REC_MEASUREMENTS.contains(&req[3]))
            {
                return None;
            }
            full_gun_reply(req)
        });
        let requests = srv.requests.clone();
        let flag = Arc::new(AtomicBool::new(false));
        let fired_at = Arc::new(Mutex::new(None::<Instant>));
        let (f_flag, f_at) = (flag.clone(), fired_at.clone());
        let timer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            *f_at.lock().unwrap() = Some(Instant::now());
            f_flag.store(true, SeqCst);
        });
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(900);
        let r = read_once_until(&path, 9600, Duration::from_millis(200), deadline, &|| {
            flag.load(SeqCst)
        });
        let elapsed = t0.elapsed();
        timer.join().unwrap();
        drop(srv);
        let abort_at = fired_at.lock().unwrap().expect("timer fired");

        assert!(
            elapsed >= Duration::from_millis(400),
            "ended early: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(1500), "took {elapsed:?}");
        assert!(!r.online);
        assert_eq!(r.error.as_deref(), Some("aborted: water protection hold"));
        let id = r.identity.expect("complete identity preserved");
        assert_eq!(id.serial, "EV0001");
        assert_eq!(id.version, "V1.0");
        assert!(r.status.is_none(), "incomplete status must not be reported");

        let reqs = requests.lock().unwrap();
        assert!(!reqs.is_empty(), "gun saw requests before abort");
        let after_flag = reqs.iter().filter(|(t, _)| *t >= abort_at).count();
        assert!(
            after_flag <= 2,
            "at most in-flight/buffered frames may be logged at/after abort: {after_flag} in {reqs:?}"
        );
        // Server-side receive timestamps lag client writes by PTY poll and CFS
        // scheduling latency on loaded CI runners; allow generous slack while
        // still catching any continued transaction stream (200 ms cadence).
        let well_after = reqs
            .iter()
            .filter(|(t, _)| *t >= abort_at + Duration::from_millis(500))
            .count();
        assert_eq!(well_after, 0, "new transactions after abort: {reqs:?}");
    }

    #[test]
    fn read_once_until_abort_interrupts_partial_frame_read_loop() {
        // Send an incomplete frame so transact stays in its internal read/retry
        // loop instead of returning a protocol error; per-tx timeout is 2 s but
        // abort at 200 ms must interrupt that loop promptly with no 2nd request.
        let (srv, path) = spawn_scripted_gun(|_| Some(vec![1, 0x04, 13, b'V']));
        let requests = srv.requests.clone();
        let started = Instant::now();
        let r = read_once_until(
            &path,
            9600,
            Duration::from_secs(2),
            started + Duration::from_secs(5),
            &|| started.elapsed() >= Duration::from_millis(200),
        );
        let elapsed = started.elapsed();
        drop(srv);
        assert!(
            elapsed >= Duration::from_millis(200),
            "ended early: {elapsed:?}"
        );
        // Overall deadline is 5 s; per-tx timeout 2 s. Returning via the abort
        // branch with error "aborted: water protection hold" (checked below)
        // proves the read loop was cut by abort rather than running out 2 s/5 s
        // timeouts, while the generous wall bound tolerates CI preemption.
        assert!(
            elapsed < Duration::from_millis(2500),
            "abort did not cut loop: {elapsed:?}"
        );
        assert!(!r.online && r.identity.is_none() && r.status.is_none());
        assert_eq!(r.error.as_deref(), Some("aborted: water protection hold"));
        assert_eq!(requests.lock().unwrap().len(), 1, "only one request frame");
    }

    #[test]
    fn read_once_until_deadline_caps_slow_transactions_and_stops_new_ones() {
        // Identity and core status answer immediately (so identity always
        // completes well before deadline); block/measurements each take 200 ms
        // so all 6 measurements alone need >=1.2 s pure sleep. per_tx_timeout
        // (3 s) exceeds the overall deadline (1.2 s) so no ordinary per-tx
        // timeout can ever fire first — the read MUST stop on the overall
        // deadline at 1.2 s via TxFailure::Deadline and write no new request.
        let (srv, path) = spawn_scripted_gun(|req| {
            if req[1] == FC_READ_INPUT
                && (req[3] == REC_STATUS_BLOCK || REC_MEASUREMENTS.contains(&req[3]))
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            full_gun_reply(req)
        });
        let requests = srv.requests.clone();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(1200);
        let r = read_once_until(&path, 9600, Duration::from_secs(3), deadline, &|| false);
        let elapsed = started.elapsed();
        drop(srv);

        assert!(
            elapsed >= Duration::from_millis(1200),
            "early return: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "overran deadline: {elapsed:?}"
        );
        assert!(!r.online && r.status.is_none());
        assert_eq!(r.error.as_deref(), Some("timeout"));
        assert!(r.identity.is_some(), "identity completed before 1.2 s");
        let reqs = requests.lock().unwrap();
        assert!(reqs.len() < 12, "ran full transaction list: {}", reqs.len());
        // Allow generous PTY server-thread receive-timestamp scheduling slack;
        // client-side read_gate runs immediately before write_all.
        assert!(
            reqs.iter()
                .all(|(t, _)| *t <= deadline + Duration::from_millis(500)),
            "requests issued past deadline: last at {:?}, deadline {deadline:?}",
            reqs.last().map(|(t, _)| *t)
        );
    }

    #[test]
    fn read_once_wrapper_still_completes_happy_path_on_pty() {
        let (srv, path) = spawn_scripted_gun(full_gun_reply);
        let requests = srv.requests.clone();
        let r = read_once(&path, 9600, Duration::from_millis(400));
        drop(srv);
        assert_eq!(r.error, None);
        assert!(r.online);
        let id = r.identity.unwrap();
        assert_eq!(
            (id.serial.as_str(), id.version.as_str()),
            ("EV0001", "V1.0")
        );
        let s = r.status.unwrap();
        assert_eq!(s.state, 0x02);
        assert_eq!(s.max_current_a(), Some(16));
        assert!(s.measurements_valid);
        assert_eq!(requests.lock().unwrap().len(), 12, "2 identity + 10 status");
    }
}

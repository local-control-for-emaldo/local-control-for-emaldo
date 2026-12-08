// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Serial-port observer for the EV-gun UART (`lce evtap <link> [logfile]`).
//
// The vendor app opens /dev/ttyCH9344USB4 for the charger and there is no way
// to sniff a UART from userland once one process owns it. Instead we put a
// *pseudo-terminal* at that path: the app opens the pty as if it were the
// device, and every byte it writes is logged (hex + timestamp) while the pty
// master stays on our side. With EVTAP_REPLY=<hex> set, each burst the app
// writes is answered with that canned frame, so the app's read path runs too.
//
// This is the same trick the emulator's serial_tap.py does for the Modbus
// ports; it lives here so the battery needs no Python.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::io::FromRawFd;

pub fn run(args: &[String]) -> i32 {
    let Some(link) = args.first() else {
        eprintln!("usage: lce evtap <device-path> [logfile]");
        return 2;
    };
    let log_path = args.get(1).cloned().unwrap_or_else(|| "/tmp/evtap.out".into());
    let reply = std::env::var("EVTAP_REPLY").ok().and_then(|h| hex(&h));
    let mut log = match OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("evtap: log {log_path}: {e}");
            return 1;
        }
    };
    // One pty: master (us) <-> slave (the app's "device").
    let (master, slave_path) = match open_pty() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("evtap: pty: {e}");
            return 1;
        }
    };
    if std::path::Path::new(link).exists() || std::fs::symlink_metadata(link).is_ok() {
        let _ = std::fs::remove_file(link);
    }
    if let Some(dir) = std::path::Path::new(link).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::os::unix::fs::symlink(&slave_path, link) {
        eprintln!("evtap: symlink {link} -> {slave_path}: {e}");
        return 1;
    }
    let mut master = unsafe { File::from_raw_fd(master) };
    let _ = writeln!(
        log,
        "{} evtap up on {} -> {} reply={}",
        stamp(),
        link,
        slave_path,
        reply.as_ref().map(|r| to_hex(r)).unwrap_or_else(|| "-".into())
    );
    let mut buf = [0u8; 4096];
    loop {
        match master.read(&mut buf) {
            Ok(0) => {}
            Ok(n) => {
                let d = &buf[..n];
                let _ = writeln!(log, "{} << {}B {}", stamp(), n, to_hex(d));
                let _ = log.flush();
                if let Some(r) = &reply {
                    let _ = master.write_all(r);
                    let _ = writeln!(log, "{} >> {}B {}", stamp(), r.len(), to_hex(r));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = writeln!(log, "{} read: {e}", stamp());
                return 1;
            }
        }
    }
}

fn stamp() -> String {
    let secs = crate::telemetry::now_unix();
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

fn to_hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex(s: &str) -> Option<Vec<u8>> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
}

/// Create a pty pair with raw line discipline; returns (master fd, slave path).
fn open_pty() -> std::io::Result<(i32, String)> {
    unsafe {
        let m = libc_open_pty()?;
        let mut name = [0i8; 128];
        let n = ptsname(m, name.as_mut_ptr(), name.len());
        if n != 0 {
            return Err(std::io::Error::from_raw_os_error(n));
        }
        let slave = std::ffi::CStr::from_ptr(name.as_ptr() as *const std::os::raw::c_char).to_string_lossy().into_owned();
        raw(m);
        Ok((m, slave))
    }
}

// Minimal posix_openpt/ptsname/tcgetattr helpers (no libc crate dependency in
// this build); declared against libc directly.
extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut i8, buflen: usize) -> i32;
    fn tcgetattr(fd: i32, t: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, act: i32, t: *const Termios) -> i32;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 32],
    c_ispeed: u32,
    c_ospeed: u32,
}

fn libc_open_pty() -> std::io::Result<i32> {
    const O_RDWR: i32 = 2;
    const O_NOCTTY: i32 = 0o400;
    unsafe {
        let m = posix_openpt(O_RDWR | O_NOCTTY);
        if m < 0 || grantpt(m) != 0 || unlockpt(m) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(m)
    }
}

fn ptsname(fd: i32, buf: *mut i8, len: usize) -> i32 {
    unsafe { ptsname_r(fd, buf, len) }
}

fn raw(fd: i32) {
    unsafe {
        let mut t: Termios = std::mem::zeroed();
        if tcgetattr(fd, &mut t) != 0 {
            return;
        }
        // cfmakeraw: no echo, no line editing, no CR/LF translation.
        let iflag = 0o0000004 | 0o0000010 | 0o0000020 | 0o0000040 | 0o0000200 | 0o0000100 | 0o0010000;
        let oflag = 0o0000001;
        let lflag = 0o0000010 | 0o0000040 | 0o0000100 | 0o100000 | 0o0020000 | 0o40000 | 0o0000002;
        t.c_iflag &= !iflag;
        t.c_oflag &= !oflag;
        t.c_lflag &= !lflag;
        t.c_cflag |= 0o60; // CS8
        let _ = tcsetattr(fd, 0, &t);
    }
}

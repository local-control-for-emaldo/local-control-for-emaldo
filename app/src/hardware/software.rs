// SPDX-License-Identifier: GPL-3.0-only
//
// What the unit is and what runs on it: identity, versions, services, devices
// and installed packages.

use super::{bytes, Section, Source};

pub fn sections(source: &Source) -> Vec<Section> {
    vec![
        system(source),
        versions(source),
        services(source),
        usb(source),
        devices(source),
        modules(source),
        packages(source),
    ]
}

/// The value of a `KEY=value` line, quotes removed.
fn setting(text: &str, key: &str) -> String {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.trim_matches('"').to_string())
        .unwrap_or_default()
}

fn system(source: &Source) -> Section {
    let mut s = Section::new("System");
    s.row("Host name", source.read("proc/sys/kernel/hostname"));
    s.row("Board", source.read("proc/device-tree/model"));
    s.row(
        "Compatible with",
        source.read("proc/device-tree/compatible"),
    );
    let cpuinfo = source.read("proc/cpuinfo");
    let serial = cpuinfo
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim() == "Serial")
        .map(|(_, v)| v.trim().to_string());
    s.row("Processor serial", serial.unwrap_or_default());
    s.row("Architecture", source.run("uname", &["-m"]));
    s.row(
        "Operating system",
        setting(&source.read("etc/os-release"), "PRETTY_NAME"),
    );
    let clock = source.run("timedatectl", &["show"]);
    s.row("Time zone", setting(&clock, "Timezone"));
    s.row("Clock synchronised", setting(&clock, "NTPSynchronized"));
    s.row("Local time", setting(&clock, "TimeUSec"));
    s.row("Hardware clock", setting(&clock, "RTCTimeUSec"));
    s
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").to_string()
}

fn versions(source: &Source) -> Section {
    let mut s = Section::new("Software versions");
    s.row("Local control for Emaldo", env!("CARGO_PKG_VERSION"));
    if let Ok(exe) = std::env::current_exe() {
        s.row("Program file", exe.display().to_string());
        if let Ok(meta) = std::fs::metadata(&exe) {
            s.row("Program size", bytes(meta.len()));
        }
    }
    s.row("Linux kernel", source.read("proc/sys/kernel/osrelease"));
    s.row("Kernel build", source.read("proc/sys/kernel/version"));
    s.row("Debian", source.read("etc/debian_version"));
    s.row("C library", first_line(&source.run("ldd", &["--version"])));
    s.row(
        "systemd",
        first_line(&source.run("systemctl", &["--version"])),
    );
    s.row("OpenSSL", first_line(&source.run("openssl", &["version"])));
    s.row("BusyBox", first_line(&source.run("busybox", &["--help"])));
    s
}

/// `systemctl list-units --plain --no-legend`: unit, load, active, sub, then
/// a free-text description.
fn parse_units(output: &str) -> Vec<Vec<String>> {
    output
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let unit = words.next()?;
            let _load = words.next()?;
            let active = words.next()?;
            let sub = words.next()?;
            let description = words.collect::<Vec<_>>().join(" ");
            Some(vec![
                unit.to_string(),
                active.to_string(),
                sub.to_string(),
                description,
            ])
        })
        .collect()
}

fn services(source: &Source) -> Section {
    let mut s = Section::new("Services").collapsed();
    let output = source.run(
        "systemctl",
        &[
            "list-units",
            "--type=service",
            "--all",
            "--plain",
            "--no-legend",
            "--no-pager",
        ],
    );
    let units = parse_units(&output);
    if !units.is_empty() {
        let count = |state: &str| units.iter().filter(|u| u[2] == state).count().to_string();
        s.row("Running", count("running"));
        s.row("Failed", count("failed"));
    }
    s.set_table(&["Service", "Active", "State", "Description"], units);
    s
}

fn usb(source: &Source) -> Section {
    let mut s = Section::new("USB devices").collapsed();
    let rows = source
        .list("sys/bus/usb/devices")
        .into_iter()
        .filter_map(|port| {
            let dir = format!("sys/bus/usb/devices/{port}");
            let read = |file: &str| source.read(&format!("{dir}/{file}"));
            let vendor = read("idVendor");
            if vendor.is_empty() {
                return None; // an interface, not a device
            }
            let id = format!("{vendor}:{}", read("idProduct"));
            Some(vec![
                port,
                id,
                read("manufacturer"),
                read("product"),
                read("speed"),
            ])
        })
        .collect();
    s.set_table(&["Port", "ID", "Maker", "Product", "Mbit/s"], rows);
    s
}

fn devices(source: &Source) -> Section {
    let mut s = Section::new("Device nodes").collapsed();
    let nodes = source.list("dev");
    for (label, prefix) in [
        ("Serial ports", "tty"),
        ("I2C buses", "i2c-"),
        ("SPI devices", "spidev"),
        ("GPIO chips", "gpiochip"),
        ("Watchdogs", "watchdog"),
        ("Real-time clocks", "rtc"),
    ] {
        let found: Vec<&str> = nodes
            .iter()
            .map(String::as_str)
            .filter(|n| n.starts_with(prefix))
            // Of the tty nodes only real ports, not virtual consoles.
            .filter(|n| {
                prefix != "tty"
                    || ["ttyS", "ttyUSB", "ttyACM", "ttyAMA", "ttymxc", "ttyCH"]
                        .iter()
                        .any(|p| n.starts_with(p))
            })
            .collect();
        s.row(label, found.join(", "));
    }
    s.row("LEDs", source.list("sys/class/leds").join(", "));
    s
}

fn modules(source: &Source) -> Section {
    let mut s = Section::new("Kernel modules").collapsed();
    let rows = source
        .read("proc/modules")
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?.to_string();
            let size = words.next()?.parse().ok()?;
            Some(vec![name, bytes(size)])
        })
        .collect();
    s.set_table(&["Module", "Size"], rows);
    s
}

/// Installed packages from dpkg's status file.
fn parse_packages(status: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = status
        .split("\n\n")
        .filter_map(|block| {
            let get = |key: &str| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix(key))
                    .map(str::trim)
            };
            // Removed packages stay listed with another status.
            if !get("Status:")?.ends_with(" installed") {
                return None;
            }
            Some(vec![
                get("Package:")?.to_string(),
                get("Version:")?.to_string(),
            ])
        })
        .collect();
    out.sort();
    out
}

fn packages(source: &Source) -> Section {
    let mut s = Section::new("Installed packages").collapsed();
    let packages = parse_packages(&source.read("var/lib/dpkg/status"));
    if !packages.is_empty() {
        s.row("Count", packages.len().to_string());
    }
    s.set_table(&["Package", "Version"], packages);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units_and_packages() {
        let units = parse_units("cron.service loaded active running Regular background daemon\n");
        assert_eq!(
            units,
            vec![vec![
                "cron.service",
                "active",
                "running",
                "Regular background daemon"
            ]]
        );
        let status = "Package: zsh\nStatus: install ok installed\nVersion: 5.8\n\n\
                      Package: gone\nStatus: deinstall ok config-files\nVersion: 1\n\n\
                      Package: bash\nStatus: install ok installed\nVersion: 5.1";
        assert_eq!(
            parse_packages(status),
            vec![vec!["bash", "5.1"], vec!["zsh", "5.8"]]
        );
        assert_eq!(
            setting("A=1\nPRETTY_NAME=\"Debian 11\"", "PRETTY_NAME"),
            "Debian 11"
        );
    }
}

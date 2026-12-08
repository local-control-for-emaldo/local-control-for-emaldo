// SPDX-License-Identifier: GPL-3.0-only
//
// Processor, memory, temperatures, storage, network and processes. Usage and
// throughput are the difference between two samples a short time apart.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::{bytes, duration, percent, Section, Source};

const SECTOR_BYTES: u64 = 512;
const LISTED_PROCESSES: usize = 20;

#[derive(Clone, Copy, Default)]
struct CpuTimes {
    busy: u64,
    total: u64,
}

struct Process {
    pid: u32,
    name: String,
    state: String,
    ticks: u64,
    threads: u64,
    resident_pages: u64,
}

struct Sample {
    at: Instant,
    /// "cpu" is all cores together, then "cpu0", "cpu1"…
    cpus: Vec<(String, CpuTimes)>,
    /// name -> (received, sent) bytes
    net: BTreeMap<String, (u64, u64)>,
    /// device -> (read, written) bytes
    disks: BTreeMap<String, (u64, u64)>,
    processes: Vec<Process>,
}

fn cpu_times(stat: &str) -> Vec<(String, CpuTimes)> {
    stat.lines()
        .filter(|line| line.starts_with("cpu"))
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let name = fields.next()?.to_string();
            // user nice system idle iowait irq softirq steal; guest time is
            // already part of user.
            let v: Vec<u64> = fields.take(8).filter_map(|f| f.parse().ok()).collect();
            let total: u64 = v.iter().sum();
            let idle = v.get(3).unwrap_or(&0) + v.get(4).unwrap_or(&0);
            Some((
                name,
                CpuTimes {
                    busy: total.saturating_sub(idle),
                    total,
                },
            ))
        })
        .collect()
}

fn disk_counters(diskstats: &str) -> BTreeMap<String, (u64, u64)> {
    diskstats
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let read: u64 = f.get(5)?.parse().ok()?;
            let written: u64 = f.get(9)?.parse().ok()?;
            Some((
                f[2].to_string(),
                (read * SECTOR_BYTES, written * SECTOR_BYTES),
            ))
        })
        .collect()
}

/// `/proc/<pid>/stat`. The name is in parentheses and may itself hold spaces.
fn parse_process(pid: u32, stat: &str) -> Option<Process> {
    let (head, tail) = stat.rsplit_once(')')?;
    let name = head.split_once('(')?.1.to_string();
    let f: Vec<&str> = tail.split_whitespace().collect();
    let number = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok());
    Some(Process {
        pid,
        name,
        state: f.first()?.to_string(),
        ticks: number(11)? + number(12)?,
        threads: number(17)?,
        resident_pages: number(21)?,
    })
}

fn take_sample(source: &Source) -> Sample {
    let counter = |name: &str, what: &str| {
        source
            .number(&format!("sys/class/net/{name}/statistics/{what}"))
            .unwrap_or(0) as u64
    };
    Sample {
        at: Instant::now(),
        cpus: cpu_times(&source.read("proc/stat")),
        net: source
            .list("sys/class/net")
            .into_iter()
            .map(|n| {
                let counters = (counter(&n, "rx_bytes"), counter(&n, "tx_bytes"));
                (n, counters)
            })
            .collect(),
        disks: disk_counters(&source.read("proc/diskstats")),
        processes: source
            .list("proc")
            .iter()
            .filter_map(|n| n.parse::<u32>().ok())
            .filter_map(|pid| parse_process(pid, &source.read(&format!("proc/{pid}/stat"))))
            .collect(),
    }
}

pub fn sections(source: &Source, span: Duration) -> Vec<Section> {
    let before = take_sample(source);
    std::thread::sleep(span);
    let after = take_sample(source);
    let seconds = after.at.duration_since(before.at).as_secs_f64().max(0.001);

    let mut out = vec![
        processor(source, &before, &after),
        memory(source),
        temperatures(source),
        filesystems(source),
    ];
    out.extend(disks(source, &before, &after, seconds));
    out.extend(network(source, &before, &after, seconds));
    out.push(processes(&before, &after));
    out
}

fn usage(before: CpuTimes, after: CpuTimes) -> f64 {
    percent(
        after.busy.saturating_sub(before.busy),
        after.total.saturating_sub(before.total),
    )
}

fn find_cpu(sample: &Sample, name: &str) -> CpuTimes {
    sample
        .cpus
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, t)| *t)
        .unwrap_or_default()
}

/// The value of a "key : value" line, as in /proc/cpuinfo.
fn field<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim())
        .unwrap_or("")
}

fn processor(source: &Source, before: &Sample, after: &Sample) -> Section {
    let mut s = Section::new("Processor");
    for (name, times) in &after.cpus {
        let used = usage(find_cpu(before, name), *times);
        let label = match name.strip_prefix("cpu") {
            Some("") => "CPU usage".to_string(),
            // One core would only repeat the total.
            Some(core) if after.cpus.len() > 2 => format!("Core {core}"),
            _ => continue,
        };
        s.meter(label, used, format!("{used:.0} %"));
    }
    let info = source.read("proc/cpuinfo");
    s.row("Model", field(&info, "model name"));
    s.row("Hardware", field(&info, "Hardware"));
    s.row("Cores", after.cpus.len().saturating_sub(1).to_string());
    s.row("BogoMIPS", field(&info, "BogoMIPS"));
    s.row("Revision", field(&info, "CPU revision"));
    let cpufreq = "sys/devices/system/cpu/cpu0/cpufreq";
    let mhz = |file: &str| {
        let khz = source.number(&format!("{cpufreq}/{file}"));
        khz.map(|v| format!("{} MHz", v / 1000)).unwrap_or_default()
    };
    s.row("Clock now", mhz("scaling_cur_freq"));
    s.row("Clock minimum", mhz("cpuinfo_min_freq"));
    s.row("Clock maximum", mhz("cpuinfo_max_freq"));
    s.row(
        "Clock governor",
        source.read(&format!("{cpufreq}/scaling_governor")),
    );
    let load = source.read("proc/loadavg");
    let load: Vec<&str> = load.split_whitespace().collect();
    if load.len() >= 4 {
        s.row("Load average (1, 5, 15 min)", load[..3].join("  "));
        s.row("Running / all threads", load[3]);
    }
    let uptime = source.read("proc/uptime");
    if let Some(up) = uptime
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
    {
        s.row("Up since boot", duration(up as u64));
    }
    let stat = source.read("proc/stat");
    for (label, key) in [
        ("Context switches", "ctxt"),
        ("Processes started", "processes"),
    ] {
        let value = stat
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or("")
            .trim();
        s.row(label, value);
    }
    s.row("Features", field(&info, "Features"));
    s
}

/// /proc/meminfo in bytes.
fn meminfo(text: &str) -> Vec<(String, u64)> {
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let mut parts = rest.split_whitespace();
            let value: u64 = parts.next()?.parse().ok()?;
            let scale = if parts.next() == Some("kB") { 1024 } else { 1 };
            Some((key.to_string(), value * scale))
        })
        .collect()
}

fn memory(source: &Source) -> Section {
    let mut s = Section::new("Memory");
    let all = meminfo(&source.read("proc/meminfo"));
    let of = |key: &str| {
        all.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| *v)
            .unwrap_or(0)
    };
    for (label, total, free) in [
        ("RAM", of("MemTotal"), of("MemAvailable")),
        ("Swap", of("SwapTotal"), of("SwapFree")),
    ] {
        if total > 0 {
            let used = total.saturating_sub(free);
            let text = format!("{} of {}", bytes(used), bytes(total));
            s.meter(label, percent(used, total), text);
        }
    }
    for (label, key) in [
        ("Total", "MemTotal"),
        ("Available", "MemAvailable"),
        ("Free", "MemFree"),
        ("Buffers", "Buffers"),
        ("Cached", "Cached"),
        ("Shared", "Shmem"),
        ("Swap total", "SwapTotal"),
    ] {
        if all.iter().any(|(k, _)| k == key) {
            s.row(label, bytes(of(key)));
        }
    }
    s
}

fn temperatures(source: &Source) -> Section {
    let mut s = Section::new("Temperatures");
    let celsius = |milli: i64| format!("{:.1} °C", milli as f64 / 1000.0);
    for zone in source.list("sys/class/thermal") {
        if let Some(t) = source.number(&format!("sys/class/thermal/{zone}/temp")) {
            let kind = source.read(&format!("sys/class/thermal/{zone}/type"));
            s.row(if kind.is_empty() { zone } else { kind }, celsius(t));
        }
    }
    for chip in source.list("sys/class/hwmon") {
        let dir = format!("sys/class/hwmon/{chip}");
        let name = source.read(&format!("{dir}/name"));
        for file in source.list(&dir) {
            let Some(sensor) = file
                .strip_suffix("_input")
                .filter(|f| f.starts_with("temp"))
            else {
                continue;
            };
            if let Some(t) = source.number(&format!("{dir}/{file}")) {
                s.row(format!("{name} {sensor}"), celsius(t));
            }
        }
    }
    s
}

/// Size, used and available space of a mounted filesystem, in bytes.
fn space(path: &std::path::Path) -> Option<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c_path` is NUL-terminated and `stats` is only read after
    // statvfs reports that it filled it in.
    let stats = unsafe {
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        if libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) != 0 {
            return None;
        }
        stats.assume_init()
    };
    // The field widths differ between the 32-bit target and the build host.
    #[allow(clippy::unnecessary_cast)]
    let (block, blocks, free, available) = (
        stats.f_frsize as u64,
        stats.f_blocks as u64,
        stats.f_bfree as u64,
        stats.f_bavail as u64,
    );
    Some((
        blocks * block,
        blocks.saturating_sub(free) * block,
        available * block,
    ))
}

fn filesystems(source: &Source) -> Section {
    let mut s = Section::new("Filesystems");
    let mut rows = Vec::new();
    let mut seen = Vec::new();
    for line in source.read("proc/mounts").lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let [device, mount, kind, options, ..] = f[..] else {
            continue;
        };
        // Pseudo filesystems report no size; automounts must not be triggered.
        if kind == "autofs" || kind.starts_with("squashfs") || seen.contains(&mount) {
            continue;
        }
        seen.push(mount);
        let Some((size, used, available)) = space(&source.path(mount.trim_start_matches('/')))
        else {
            continue;
        };
        if size == 0 {
            continue;
        }
        // Like df: the share of what an ordinary write can use.
        let share = percent(used, used + available);
        if !matches!(kind, "tmpfs" | "devtmpfs" | "efivarfs") {
            let text = format!(
                "{} of {}, {} free",
                bytes(used),
                bytes(size),
                bytes(available)
            );
            s.meter(format!("{mount} ({kind})"), share, text);
        }
        rows.push(vec![
            mount.to_string(),
            device.to_string(),
            kind.to_string(),
            bytes(size),
            bytes(used),
            bytes(available),
            format!("{share:.0} %"),
            options.split(',').next().unwrap_or("").to_string(),
        ]);
    }
    s.set_table(
        &[
            "Mounted on",
            "Device",
            "Type",
            "Size",
            "Used",
            "Free",
            "Use",
            "Mode",
        ],
        rows,
    );
    s
}

fn rate(before: u64, after: u64, seconds: f64) -> String {
    format!(
        "{}/s",
        bytes((after.saturating_sub(before) as f64 / seconds) as u64)
    )
}

/// Real storage chips and cards: no RAM disks, loop devices or the like.
fn is_disk(name: &str) -> bool {
    !["ram", "loop", "zram", "dm-"]
        .iter()
        .any(|p| name.starts_with(p))
}

fn disks(source: &Source, before: &Sample, after: &Sample, seconds: f64) -> Vec<Section> {
    source
        .list("sys/block")
        .into_iter()
        .filter(|name| is_disk(name))
        .map(|name| disk(source, &name, before, after, seconds))
        .collect()
}

/// eMMC wear is reported in steps of ten percent of the rated life.
fn emmc_life(code: &str) -> String {
    let step = |part: &str| -> Option<String> {
        let v = u8::from_str_radix(part.trim_start_matches("0x"), 16).ok()?;
        match v {
            1..=10 => Some(format!("{}–{} % used", (v - 1) * 10, v * 10)),
            11 => Some("over its rated life".into()),
            _ => None,
        }
    };
    let parts: Vec<String> = code.split_whitespace().filter_map(step).collect();
    parts.join(" / ")
}

fn disk(source: &Source, name: &str, before: &Sample, after: &Sample, seconds: f64) -> Section {
    let mut s = Section::new(format!("Storage device {name}"));
    let dir = format!("sys/block/{name}");
    if let Some(sectors) = source.number(&format!("{dir}/size")) {
        s.row("Capacity", bytes(sectors as u64 * SECTOR_BYTES));
    }
    for (label, file) in [
        ("Type", "type"),
        ("Name", "name"),
        ("Model", "model"),
        ("Vendor", "vendor"),
        ("Manufacturer ID", "manfid"),
        ("Made", "date"),
        ("Firmware revision", "fwrev"),
        ("Hardware revision", "hwrev"),
    ] {
        s.row(label, source.read(&format!("{dir}/device/{file}")));
    }
    s.row(
        "Wear (type A / B)",
        emmc_life(&source.read(&format!("{dir}/device/life_time"))),
    );
    let reserve = match source.read(&format!("{dir}/device/pre_eol_info")).as_str() {
        "0x01" => "normal",
        "0x02" => "warning: 80 % of the reserve used",
        "0x03" => "urgent: reserve almost used up",
        _ => "",
    };
    s.row("Spare blocks", reserve);
    if let (Some(&(read0, write0)), Some(&(read1, write1))) =
        (before.disks.get(name), after.disks.get(name))
    {
        s.row("Read since boot", bytes(read1));
        s.row("Written since boot", bytes(write1));
        s.row("Reading now", rate(read0, read1, seconds));
        s.row("Writing now", rate(write0, write1, seconds));
    }
    let partitions = source
        .list(&dir)
        .into_iter()
        .filter(|p| p.starts_with(name))
        .filter_map(|p| {
            let sectors = source.number(&format!("{dir}/{p}/size"))?;
            Some(vec![p, bytes(sectors as u64 * SECTOR_BYTES)])
        })
        .collect();
    s.set_table(&["Partition", "Size"], partitions);
    s
}

/// Interface -> addresses, from `ip -o addr`.
fn addresses(output: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in output.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if let [_, interface, family, address, ..] = f[..] {
            if family.starts_with("inet") {
                out.entry(interface.to_string())
                    .or_default()
                    .push(address.to_string());
            }
        }
    }
    out
}

/// Default gateways from /proc/net/route, whose addresses are hex in memory
/// order (little-endian on both the target and the build host).
fn gateways(route: &str) -> Vec<String> {
    route
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.get(1) != Some(&"00000000") {
                return None;
            }
            let raw = u32::from_str_radix(f.get(2)?, 16).ok()?;
            let ip = std::net::Ipv4Addr::from(raw.to_le_bytes());
            Some(format!("{ip} via {}", f[0]))
        })
        .collect()
}

fn network(source: &Source, before: &Sample, after: &Sample, seconds: f64) -> Vec<Section> {
    let addresses = addresses(&source.run("ip", &["-o", "addr"]));
    let wireless = source.read("proc/net/wireless");

    let mut general = Section::new("Network");
    general.row(
        "Default gateway",
        gateways(&source.read("proc/net/route")).join(", "),
    );
    let resolv = source.read("etc/resolv.conf");
    let dns: Vec<&str> = resolv
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver "))
        .map(str::trim)
        .collect();
    general.row("DNS servers", dns.join(", "));

    let mut out = vec![general];
    for (name, &(rx, tx)) in &after.net {
        let dir = format!("sys/class/net/{name}");
        let mut s = Section::new(format!("Interface {name}"));
        let (rx0, tx0) = before.net.get(name).copied().unwrap_or((rx, tx));
        s.row("State", source.read(&format!("{dir}/operstate")));
        s.row(
            "Addresses",
            addresses
                .get(name)
                .map(|a| a.join(", "))
                .unwrap_or_default(),
        );
        s.row("MAC address", source.read(&format!("{dir}/address")));
        s.row("Driver", source.link_name(&format!("{dir}/device/driver")));
        s.row("MTU", source.read(&format!("{dir}/mtu")));
        if let Some(mbit) = source.number(&format!("{dir}/speed")).filter(|&v| v > 0) {
            s.row("Link speed", format!("{mbit} Mbit/s"));
        }
        s.row("Receiving now", rate(rx0, rx, seconds));
        s.row("Sending now", rate(tx0, tx, seconds));
        s.row("Received", bytes(rx));
        s.row("Sent", bytes(tx));
        for (label, file) in [
            ("Packets received", "rx_packets"),
            ("Packets sent", "tx_packets"),
            ("Receive errors", "rx_errors"),
            ("Send errors", "tx_errors"),
            ("Dropped on receive", "rx_dropped"),
            ("Dropped on send", "tx_dropped"),
        ] {
            s.row(label, source.read(&format!("{dir}/statistics/{file}")));
        }
        wireless_rows(source, name, &wireless, &mut s);
        out.push(s);
    }
    out
}

fn wireless_rows(source: &Source, name: &str, wireless: &str, s: &mut Section) {
    let prefix = format!("{name}:");
    let Some(line) = wireless
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(&prefix))
    else {
        return;
    };
    if let Some(level) = line.split_whitespace().nth(3) {
        s.row(
            "Wi-Fi signal",
            format!("{} dBm", level.trim_end_matches('.')),
        );
    }
    // `link` only reports the current association; it never holds the key.
    let link = source.run("iw", &["dev", name, "link"]);
    for (label, key) in [
        ("Wi-Fi network", "SSID"),
        ("Wi-Fi frequency", "freq"),
        ("Wi-Fi bit rate", "tx bitrate"),
    ] {
        s.row(label, field(&link, key));
    }
}

fn processes(before: &Sample, after: &Sample) -> Section {
    let mut s = Section::new("Processes").collapsed();
    s.row("Running processes", after.processes.len().to_string());
    // SAFETY: sysconf takes no pointers.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64;
    let all_cpus = find_cpu(after, "cpu")
        .total
        .saturating_sub(find_cpu(before, "cpu").total);
    let earlier: BTreeMap<u32, u64> = before.processes.iter().map(|p| (p.pid, p.ticks)).collect();
    let share = |p: &Process| {
        let ticks = earlier
            .get(&p.pid)
            .map_or(0, |t| p.ticks.saturating_sub(*t));
        percent(ticks, all_cpus)
    };
    let mut busiest: Vec<&Process> = after.processes.iter().collect();
    busiest.sort_by(|a, b| {
        share(b)
            .total_cmp(&share(a))
            .then(b.resident_pages.cmp(&a.resident_pages))
    });
    // Names only: command lines can carry passwords.
    let rows = busiest
        .into_iter()
        .take(LISTED_PROCESSES)
        .map(|p| {
            vec![
                p.pid.to_string(),
                p.name.clone(),
                format!("{:.1} %", share(p)),
                bytes(p.resident_pages * page),
                p.threads.to_string(),
                p.state.clone(),
            ]
        })
        .collect();
    s.set_table(&["PID", "Name", "CPU", "Memory", "Threads", "State"], rows);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cpu_usage_from_two_samples() {
        let a = cpu_times("cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 100 0 100 800 0 0 0 0 0 0\nctxt 5");
        let b = cpu_times("cpu  150 0 150 900 0 0 0 0 0 0");
        assert_eq!(a.len(), 2);
        assert_eq!(usage(a[0].1, b[0].1), 50.0);
    }

    #[test]
    fn parses_a_process_with_spaces_in_its_name() {
        let stat =
            "42 (my (odd) name) S 1 42 42 0 -1 0 0 0 0 0 30 12 0 0 20 0 3 0 100 1000000 250 0";
        let p = parse_process(42, stat).unwrap();
        assert_eq!((p.name.as_str(), p.state.as_str()), ("my (odd) name", "S"));
        assert_eq!((p.ticks, p.threads, p.resident_pages), (42, 3, 250));
        assert!(parse_process(1, "garbage").is_none());
    }

    #[test]
    fn parses_network_files() {
        let route = "Iface\tDestination\tGateway\nwlan0\t00000000\tFE01A8C0\t0003\n\
                     wlan0\t0001A8C0\t00000000\t0001";
        assert_eq!(gateways(route), vec!["192.168.1.254 via wlan0"]);
        let ip = "5: wlan0    inet 192.168.1.192/24 brd 192.168.1.255 scope global wlan0";
        assert_eq!(addresses(ip)["wlan0"], vec!["192.168.1.192/24"]);
    }

    #[test]
    fn parses_memory_and_disk_figures() {
        assert_eq!(
            meminfo("MemTotal: 2 kB\nHugePages_Total: 3"),
            vec![
                ("MemTotal".to_string(), 2048),
                ("HugePages_Total".to_string(), 3),
            ]
        );
        let stats = disk_counters(" 179 0 mmcblk1 10 0 4 0 20 0 8 0 0 0 0");
        assert_eq!(stats["mmcblk1"], (2048, 4096));
        assert_eq!(emmc_life("0x01 0x0b"), "0–10 % used / over its rated life");
        assert_eq!(emmc_life(""), "");
        assert!(is_disk("mmcblk1") && !is_disk("ram0") && !is_disk("loop3"));
    }

    #[test]
    fn builds_sections_from_a_tree_and_tolerates_an_empty_one() {
        let root = std::env::temp_dir().join(format!("lce-hw-{}", std::process::id()));
        let thermal = root.join("sys/class/thermal/thermal_zone0");
        std::fs::create_dir_all(&thermal).unwrap();
        std::fs::write(thermal.join("temp"), "47653\n").unwrap();
        std::fs::write(thermal.join("type"), "imx_thermal_zone\n").unwrap();
        let sections = sections(&Source::fixture(root), Duration::from_millis(1));
        let temps = sections.iter().find(|s| s.title == "Temperatures").unwrap();
        assert_eq!(
            temps.rows,
            vec![("imx_thermal_zone".to_string(), "47.7 °C".to_string())]
        );

        let empty = super::sections(&Source::fixture("/nonexistent".into()), Duration::ZERO);
        assert!(empty
            .iter()
            .all(|s| s.meters.is_empty() && s.table.is_none()));
    }
}

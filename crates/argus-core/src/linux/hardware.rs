//! Linux hardware discovery and telemetry from `/proc` and `/sys`.
//!
//! Covers CPU identity/topology/clocks, memory capacity, physical block disks
//! and I/O rates, network adapters and throughput, batteries, and hwmon/RAPL
//! temperature and power readings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::collector::HardwareSource;
use crate::gpu_process::GpuAdapters;
use crate::hardware::{
    BatteryInfo, BatteryStats, CpuInfo, CpuPower, DiskInfo, DiskStats, Hardware, MemoryInfo,
    NicInfo, NicStats,
};

use super::gpu::LinuxGpuTracker;
use super::sensors::Sensors;
use super::{block, pci, topology};

fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_u64(path: impl AsRef<Path>) -> Option<u64> {
    read_trimmed(path)?.parse().ok()
}

/// Names of ARM cores, which their systems give as numbers only.
fn arm_core(implementer: u32, part: u32) -> Option<&'static str> {
    Some(match (implementer, part) {
        (0x41, 0xd03) => "Cortex-A53",
        (0x41, 0xd05) => "Cortex-A55",
        (0x41, 0xd07) => "Cortex-A57",
        (0x41, 0xd08) => "Cortex-A72",
        (0x41, 0xd0a) => "Cortex-A75",
        (0x41, 0xd0b) => "Cortex-A76",
        (0x41, 0xd0c) => "Neoverse-N1",
        (0x41, 0xd0d) => "Cortex-A77",
        (0x41, 0xd40) => "Neoverse-V1",
        (0x41, 0xd41) => "Cortex-A78",
        (0x41, 0xd44) => "Cortex-X1",
        (0x41, 0xd46) => "Cortex-A510",
        (0x41, 0xd47) => "Cortex-A710",
        (0x41, 0xd48) => "Cortex-X2",
        (0x41, 0xd49) => "Neoverse-N2",
        (0x41, 0xd4d) => "Cortex-A715",
        (0x41, 0xd4e) => "Cortex-X3",
        (0x41, 0xd4f) => "Neoverse-V2",
        (0x51, 0x001) => "Qualcomm Oryon",
        (0x61, 0x022..=0x025 | 0x028 | 0x029) => "Apple M1",
        (0x61, 0x032..=0x035 | 0x038 | 0x039) => "Apple M2",
        (0xc0, _) => "Ampere",
        _ => return None,
    })
}

/// The extensions Argus lists, by their names in `/proc/cpuinfo`.
const INSTRUCTIONS: &[(&str, &str)] = &[
    ("sse", "SSE"),
    ("sse2", "SSE2"),
    ("pni", "SSE3"),
    ("ssse3", "SSSE3"),
    ("sse4_1", "SSE4.1"),
    ("sse4_2", "SSE4.2"),
    ("avx", "AVX"),
    ("fma", "FMA"),
    ("aes", "AES"),
    ("f16c", "F16C"),
    ("popcnt", "POPCNT"),
    ("pclmulqdq", "PCLMULQDQ"),
    ("avx2", "AVX2"),
    ("bmi1", "BMI1"),
    ("bmi2", "BMI2"),
    ("adx", "ADX"),
    ("sha_ni", "SHA"),
    ("avx512f", "AVX-512F"),
    ("avx512dq", "AVX-512DQ"),
    ("avx512cd", "AVX-512CD"),
    ("avx512bw", "AVX-512BW"),
    ("avx512vl", "AVX-512VL"),
    ("avx512_vnni", "AVX-512VNNI"),
    ("vaes", "VAES"),
    ("vpclmulqdq", "VPCLMULQDQ"),
    ("avx512_fp16", "AVX-512FP16"),
    ("amx_tile", "AMX-TILE"),
    ("amx_bf16", "AMX-BF16"),
    ("amx_int8", "AMX-INT8"),
    ("avx_vnni", "AVX-VNNI"),
    ("avx512_bf16", "AVX-512BF16"),
    ("abm", "LZCNT"),
    ("sse4a", "SSE4a"),
    ("asimd", "NEON"),
    ("crc32", "CRC32"),
    ("atomics", "LSE"),
    ("asimddp", "DotProd"),
    ("jscvt", "JSCVT"),
    ("lrcpc", "LRCPC"),
    ("sve", "SVE"),
    ("sve2", "SVE2"),
    ("uscat", "LSE2"),
    ("sha3", "SHA3"),
    ("sha512", "SHA512"),
    ("fphp", "FP16"),
    ("bf16", "BF16"),
    ("i8mm", "I8MM"),
];

/// What `/proc/cpuinfo` says of the first processor.
fn parse_cpuinfo(text: &str) -> CpuInfo {
    let mut info = CpuInfo::default();
    let first = text.split("\n\n").next().unwrap_or_default();
    let (mut implementer, mut part) = (0, 0);
    for line in first.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let number = || match value.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).unwrap_or(0),
            None => value.parse().unwrap_or(0),
        };
        match key.trim() {
            "model name" => info.name = value.to_owned(),
            "vendor_id" => info.vendor = value.to_owned(),
            "cpu family" => info.family = number(),
            "model" => info.model = number(),
            "stepping" => info.stepping = number(),
            "microcode" => info.microcode = Some(number()),
            "CPU implementer" => implementer = number(),
            "CPU part" => part = number(),
            "flags" | "Features" => {
                let flags: HashSet<&str> = value.split_ascii_whitespace().collect();
                info.virtualization = flags.contains("vmx") || flags.contains("svm");
                info.instructions = INSTRUCTIONS
                    .iter()
                    .filter(|(flag, _)| flags.contains(flag))
                    .map(|&(_, name)| name)
                    .collect();
            }
            _ => {}
        }
    }
    if info.name.is_empty()
        && let Some(core) = arm_core(implementer, part)
    {
        info.name = core.to_owned();
    }
    info
}

/// The speed the maker rates the processor at. The highest clock is not it.
fn base_mhz(name: &str) -> Option<u32> {
    let cpu = Path::new("/sys/devices/system/cpu/cpu0");
    if let Some(khz) = read_u64(cpu.join("cpufreq/base_frequency")) {
        return Some((khz / 1000) as u32);
    }
    if let Some(mhz) = read_u64(cpu.join("acpi_cppc/nominal_freq")).filter(|mhz| *mhz > 0) {
        return Some(mhz as u32);
    }
    // Intel(R) Core(TM) i7-8550U CPU @ 1.80GHz
    let ghz: f64 = name
        .rsplit_once('@')?
        .1
        .trim()
        .strip_suffix("GHz")?
        .parse()
        .ok()?;
    Some((ghz * 1000.0).round() as u32)
}

fn read_cpu_info() -> CpuInfo {
    let mut info = parse_cpuinfo(&fs::read_to_string("/proc/cpuinfo").unwrap_or_default());
    info.base_mhz = base_mhz(&info.name).unwrap_or(0);
    info.virtualization |= Path::new("/dev/kvm").exists();
    if let Some(topology) = topology::discover(Path::new("/sys/devices")) {
        info.logical = topology.threads.len() as u32;
        info.threads = topology.threads;
        info.cores = topology.cores;
        info.sockets = topology.sockets;
        info.performance_cores = topology.performance_cores;
        info.efficiency_cores = topology.efficiency_cores;
        [info.l1, info.l2, info.l3] = topology.caches;
    } else {
        info.logical = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        info.cores = info.logical;
        info.sockets = 1;
    }
    info
}

fn read_core_clocks(cpu: &CpuInfo) -> (Option<u32>, Vec<u32>) {
    let mut clocks = vec![0u32; cpu.logical as usize];
    let mut any_sysfs = false;
    for (thread, slot) in cpu.threads.iter().zip(&mut clocks) {
        let path = format!(
            "/sys/devices/system/cpu/cpu{}/cpufreq/scaling_cur_freq",
            thread.processor
        );
        if let Some(khz) = read_u64(path) {
            *slot = (khz / 1000) as u32;
            any_sysfs = true;
        }
    }
    if !any_sysfs {
        if let Ok(text) = fs::read_to_string("/proc/cpuinfo") {
            let mut idx = 0usize;
            for line in text.lines() {
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim() == "cpu MHz" {
                        if let Ok(mhz) = v.trim().parse::<f64>() {
                            if idx < clocks.len() {
                                clocks[idx] = mhz.round() as u32;
                            }
                            idx += 1;
                        }
                    }
                }
            }
        }
    }
    let valid: Vec<u64> = clocks
        .iter()
        .copied()
        .filter(|&m| m > 0)
        .map(u64::from)
        .collect();
    let avg = if valid.is_empty() {
        None
    } else {
        Some((valid.iter().sum::<u64>() / valid.len() as u64) as u32)
    };
    (avg, clocks)
}

/// The memory the firmware hands over, in the blocks the kernel manages it
/// in; what `MemTotal` leaves out is reserved. Speed and slots are for
/// administrators only.
fn read_memory_info() -> MemoryInfo {
    let dir = Path::new("/sys/devices/system/memory");
    let block = read_trimmed(dir.join("block_size_bytes"))
        .and_then(|size| u64::from_str_radix(&size, 16).ok())
        .unwrap_or(0);
    let blocks = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.strip_prefix("memory")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
            }) && read_trimmed(entry.path().join("state")).as_deref() == Some("online")
        })
        .count() as u64;
    let total = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            let line = text
                .lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))?;
            line.split_ascii_whitespace().next()?.parse::<u64>().ok()
        })
        .unwrap_or(0)
        * 1024;
    let blocks = block * blocks;
    MemoryInfo {
        // Large blocks can overlap a hole in the addresses.
        installed: if blocks > total && blocks - total < total / 4 {
            blocks
        } else {
            total
        },
        ..MemoryInfo::default()
    }
}

#[derive(Clone, Copy, Default)]
struct DiskSample {
    reads_completed: u64,
    sectors_read: u64,
    read_ms: u64,
    writes_completed: u64,
    sectors_written: u64,
    write_ms: u64,
    io_ms: u64,
}

fn parse_diskstats() -> HashMap<String, DiskSample> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string("/proc/diskstats") else {
        return map;
    };
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 14 {
            continue;
        }
        let name = cols[2].to_owned();
        let sample = DiskSample {
            reads_completed: cols[3].parse().unwrap_or(0),
            sectors_read: cols[5].parse().unwrap_or(0),
            read_ms: cols[6].parse().unwrap_or(0),
            writes_completed: cols[7].parse().unwrap_or(0),
            sectors_written: cols[9].parse().unwrap_or(0),
            write_ms: cols[10].parse().unwrap_or(0),
            io_ms: cols[12].parse().unwrap_or(0),
        };
        map.insert(name, sample);
    }
    map
}

/// Real disks, not those made of others, of files or of memory, nor a drive
/// for discs.
fn is_disk(dir: &Path, name: &str) -> bool {
    dir.join("device").exists()
        && !["sr", "fd", "loop", "ram", "zram", "dm-", "md"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        && !(name.starts_with("mmcblk") && (name.contains("boot") || name.ends_with("rpmb")))
        && read_u64(dir.join("hidden")).unwrap_or(0) == 0
}

/// Name of the drive as its maker gives it; the system's name for it is
/// always there and tells equal drives apart.
fn disk_model(dir: &Path, name: &str) -> String {
    let part = |file: &str| read_trimmed(dir.join("device").join(file)).unwrap_or_default();
    let model = [part("model"), part("name")]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_default();
    let vendor = part("vendor");
    // SATA drives all say "ATA", and virtual ones give a number.
    let vendor = Some(vendor.as_str())
        .filter(|v| !v.is_empty() && *v != "ATA" && !v.starts_with("0x") && !model.starts_with(*v));
    let full = match vendor {
        Some(vendor) if !model.is_empty() => format!("{vendor} {model}"),
        _ => model,
    };
    if full.is_empty() {
        name.to_owned()
    } else {
        format!("{full} ({name})")
    }
}

/// The same drive keeps this when the system names it differently next time.
fn disk_identity(dir: &Path, name: &str) -> String {
    ["wwid", "device/wwid", "device/serial", "device/cid"]
        .iter()
        .find_map(|file| read_trimmed(dir.join(file)))
        .unwrap_or_else(|| name.to_owned())
}

fn classify_disk_bus(name: &str, block_path: &Path) -> &'static str {
    if name.starts_with("nvme") {
        return "nvme";
    }
    if name.starts_with("mmcblk") {
        return "sd";
    }
    if name.starts_with("vd") || name.starts_with("xvd") {
        return "virtual";
    }
    if let Ok(link) = fs::read_link(block_path) {
        let s = link.to_string_lossy();
        if s.contains("/usb") {
            return "usb";
        }
        if s.contains("/virtio") {
            return "virtual";
        }
        if s.contains("/ata") {
            return "sata";
        }
        if s.contains("/nvme") {
            return "nvme";
        }
    }
    if name.starts_with("sd") {
        return "scsi";
    }
    "other"
}

/// Where a drive's thermometer is: on NVMe the controller's own folder or,
/// before Linux 6, that of its PCI function.
fn disk_thermometer(dir: &Path) -> Option<std::path::PathBuf> {
    ["device", "device/hwmon", "device/device/hwmon"]
        .iter()
        .flat_map(|folder| {
            fs::read_dir(dir.join(folder))
                .into_iter()
                .flatten()
                .flatten()
        })
        .find(|entry| {
            let name = entry.file_name();
            name != "hwmon" && name.to_string_lossy().starts_with("hwmon")
        })
        .map(|entry| entry.path())
}

fn read_celsius(path: impl AsRef<Path>) -> Option<f32> {
    let celsius = read_trimmed(path)?.parse::<i64>().ok()? as f32 / 1000.0;
    (1.0..=150.0).contains(&celsius).then_some(celsius)
}

struct Disk {
    name: String,
    info: Arc<DiskInfo>,
    thermometer: Option<std::path::PathBuf>,
    temperature: Option<f32>,
    warning: Option<f32>,
}

fn list_disks() -> Vec<Disk> {
    let mut folders = block::folders_by_disk();
    let mut names: Vec<String> = fs::read_dir("/sys/block")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut disks = Vec::new();
    for name in names {
        let dir = Path::new("/sys/block").join(&name);
        let sectors = read_u64(dir.join("size")).unwrap_or(0);
        if sectors == 0 || !is_disk(&dir, &name) {
            continue;
        }
        let bus = classify_disk_bus(&name, &dir);
        let thermometer = disk_thermometer(&dir);
        disks.push(Disk {
            info: Arc::new(DiskInfo {
                index: disks.len() as u32,
                instance: 0,
                history_id: disk_identity(&dir, &name),
                model: disk_model(&dir, &name),
                reported_model: None,
                size: sectors.saturating_mul(512),
                bus,
                // A virtual disk calls itself spinning whatever it is on.
                ssd: read_u64(dir.join("queue/rotational"))
                    .map(|spinning| spinning == 0)
                    .filter(|_| bus != "virtual"),
                removable: read_u64(dir.join("removable")).unwrap_or(0) != 0,
                volumes: folders.remove(&name).unwrap_or_default(),
                driver: None,
            }),
            warning: thermometer
                .as_ref()
                .and_then(|dir| read_celsius(dir.join("temp1_max"))),
            thermometer,
            temperature: None,
            name,
        });
    }
    disks
}

#[derive(Clone, Copy, Default)]
struct NetBytes {
    rx: u64,
    tx: u64,
}

fn parse_proc_net_dev() -> HashMap<String, NetBytes> {
    let mut map = HashMap::new();
    let Ok(text) = fs::read_to_string("/proc/net/dev") else {
        return map;
    };
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 9 {
            continue;
        }
        let rx = cols[0].parse().unwrap_or(0);
        let tx = cols[8].parse().unwrap_or(0);
        map.insert(iface.trim().to_owned(), NetBytes { rx, tx });
    }
    map
}

fn read_interface_ips() -> HashMap<String, (Vec<String>, Vec<String>)> {
    let mut out: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_name.is_null() && !ifa.ifa_addr.is_null() {
                if let Ok(name) = std::ffi::CStr::from_ptr(ifa.ifa_name).to_str() {
                    let family = (*ifa.ifa_addr).sa_family as i32;
                    if family == libc::AF_INET {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)).to_string();
                        let entry = out.entry(name.to_owned()).or_default();
                        if !entry.0.contains(&ip) {
                            entry.0.push(ip);
                        }
                    } else if family == libc::AF_INET6 {
                        let sin6 = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                        let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr).to_string();
                        let entry = out.entry(name.to_owned()).or_default();
                        if !entry.1.contains(&ip) {
                            entry.1.push(ip);
                        }
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

fn read_batteries() -> Vec<BatteryStats> {
    let mut list = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return list;
    };
    let mut dirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for path in dirs {
        if read_trimmed(path.join("type")).as_deref() != Some("Battery") {
            continue;
        }
        // Mice, keyboards and headsets have batteries of their own.
        if read_trimmed(path.join("scope")).as_deref() == Some("Device")
            || read_u64(path.join("present")) == Some(0)
        {
            continue;
        }
        let id = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("BAT0")
            .to_owned();
        let voltage_uv = read_u64(path.join("voltage_now"));
        let to_mwh = |energy_uwh: Option<u64>, charge_uah: Option<u64>| -> Option<u32> {
            if let Some(e) = energy_uwh {
                return Some((e / 1000) as u32);
            }
            let c = charge_uah?;
            let v = voltage_uv?;
            Some(((c as u128 * v as u128) / 1_000_000_000) as u32)
        };
        let designed_capacity = to_mwh(
            read_u64(path.join("energy_full_design")),
            read_u64(path.join("charge_full_design")),
        );
        let full_capacity = to_mwh(
            read_u64(path.join("energy_full")),
            read_u64(path.join("charge_full")),
        );
        let capacity = to_mwh(
            read_u64(path.join("energy_now")),
            read_u64(path.join("charge_now")),
        );
        let status_raw = read_trimmed(path.join("status")).unwrap_or_default();
        let (state, plugged_in) = match status_raw.as_str() {
            "Charging" => ("charging", true),
            "Discharging" => ("discharging", false),
            "Full" => ("full", true),
            _ => ("idle", true),
        };
        // Some batteries give a negative rate while discharging, others not.
        let magnitude = |file: &str| {
            let value = read_trimmed(path.join(file))?.parse::<i64>().ok()?;
            Some(value.unsigned_abs())
        };
        let power_mw = magnitude("power_now")
            .map(|uw| (uw / 1000) as i32)
            .or_else(|| {
                let ua = magnitude("current_now")?;
                let uv = voltage_uv?;
                Some(((ua as u128 * uv as u128) / 1_000_000_000) as i32)
            })
            .map(|mw| if state == "discharging" { -mw } else { mw });
        let remaining = match (state, capacity, power_mw) {
            ("discharging", Some(mwh), Some(mw)) if mw <= -100 => {
                Some((f64::from(mwh) / f64::from(-mw) * 3600.0) as u32)
            }
            _ => None,
        };
        let percent = read_u64(path.join("capacity"))
            .map(|c| c.min(100) as f32)
            .or_else(|| {
                let rem = capacity? as f32;
                let full = full_capacity? as f32;
                (full > 0.0).then(|| (rem / full * 100.0).clamp(0.0, 100.0))
            })
            .unwrap_or(0.0);

        let info = Arc::new(BatteryInfo {
            id: id.clone(),
            name: read_trimmed(path.join("model_name")).unwrap_or(id),
            manufacturer: read_trimmed(path.join("manufacturer")).unwrap_or_default(),
            serial: read_trimmed(path.join("serial_number")).unwrap_or_default(),
            chemistry: read_trimmed(path.join("technology")).unwrap_or_default(),
            designed_capacity,
            full_capacity,
            cycle_count: read_u64(path.join("cycle_count")).map(|v| v as u32),
            manufactured: None,
        });

        list.push(BatteryStats {
            info,
            percent,
            capacity,
            rate: power_mw,
            voltage: voltage_uv.map(|uv| (uv / 1000) as u32),
            state,
            plugged_in,
            critical: percent <= 5.0 && !plugged_in,
            remaining,
            temperature: read_trimmed(path.join("temp"))
                .and_then(|tenths| tenths.parse::<i32>().ok())
                .map(|tenths| tenths as f32 / 10.0)
                .filter(|celsius| (1.0..=100.0).contains(celsius)),
            ..BatteryStats::default()
        });
    }
    list
}

/// Energy the packages have used so far. Linux keeps it to administrators
/// unless the owner of the computer allows more.
fn read_package_energy() -> Option<u64> {
    let mut total = None;
    for package in 0..8 {
        let path = format!("/sys/class/powercap/intel-rapl:{package}/energy_uj");
        match read_u64(path) {
            Some(energy) => total = Some(total.unwrap_or(0) + energy),
            None => break,
        }
    }
    total
}

/// Physical adapters, and the tunnels of VPNs. Bridges and the pairs of
/// containers only carry on the traffic of another adapter.
fn nic_kind(dir: &Path) -> Option<&'static str> {
    if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        return Some("wifi");
    }
    if dir.join("device").exists() {
        // Mobile broadband and phones used as modems.
        let wwan = fs::read_to_string(dir.join("uevent"))
            .is_ok_and(|text| text.lines().any(|line| line == "DEVTYPE=wwan"));
        return Some(if wwan { "other" } else { "ethernet" });
    }
    const PPP: u64 = 512;
    const NO_HARDWARE: u64 = 65534;
    matches!(read_u64(dir.join("type")), Some(PPP | NO_HARDWARE)).then_some("virtual")
}

/// The adapter's model from its PCI or USB identity.
fn nic_model(dir: &Path) -> Option<String> {
    let device = dir.join("device");
    let hex = |file: &str| {
        let text = read_trimmed(device.join(file))?;
        u16::from_str_radix(text.trim_start_matches("0x"), 16).ok()
    };
    if let (Some(vendor), Some(model)) = (hex("vendor"), hex("device")) {
        return pci::device_name(vendor, model);
    }
    // The network function of a USB device is a folder inside it.
    let usb = fs::canonicalize(device).ok()?;
    let usb = usb.parent()?;
    let product = read_trimmed(usb.join("product"))?;
    Some(match read_trimmed(usb.join("manufacturer")) {
        Some(maker) if !product.starts_with(&maker) => format!("{maker} {product}"),
        _ => product,
    })
}

fn list_nics() -> Vec<Arc<NicInfo>> {
    let mut addresses = read_interface_ips();
    let names: BTreeMap<String, std::path::PathBuf> = fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .filter(|(name, _)| name != "lo")
        .collect();
    names
        .into_iter()
        .filter_map(|(name, dir)| {
            let kind = nic_kind(&dir)?;
            let (ipv4, ipv6) = addresses.remove(&name).unwrap_or_default();
            let state = read_trimmed(dir.join("operstate")).unwrap_or_default();
            if state == "down" && ipv4.is_empty() && ipv6.is_empty() {
                return None;
            }
            // Reads as an error or -1 where the adapter gives none, as Wi-Fi.
            let link_speed = read_u64(dir.join("speed"))
                .filter(|megabits| *megabits < 1_000_000)
                .unwrap_or(0)
                * 1_000_000;
            Some(Arc::new(NicInfo {
                id: name.clone(),
                history_guid: name.clone(),
                description: nic_model(&dir).unwrap_or_else(|| name.clone()),
                name,
                kind,
                link_speed,
                receive_link_speed: link_speed,
                transmit_link_speed: link_speed,
                mac: read_trimmed(dir.join("address"))
                    .filter(|mac| mac != "00:00:00:00:00:00")
                    .map(|mac| mac.to_ascii_uppercase()),
                ipv4,
                ipv6,
            }))
        })
        .collect()
}

/// Devices come and go rarely; their lists are read again after this many
/// samples, as are temperatures of drives, which ask the drive itself.
const LIST_EVERY: u32 = 10;

pub struct LinuxHardwareSource {
    cpu: Arc<CpuInfo>,
    memory: Arc<MemoryInfo>,
    gpu: LinuxGpuTracker,
    sensors: Sensors,
    round: u32,
    disks: Vec<Disk>,
    nics: Vec<Arc<NicInfo>>,
    prev_instant: Option<Instant>,
    prev_disks: HashMap<String, DiskSample>,
    prev_nics: HashMap<String, NetBytes>,
    prev_energy: Option<u64>,
}

impl LinuxHardwareSource {
    pub fn new() -> Self {
        let cpu = Arc::new(read_cpu_info());
        Self {
            sensors: Sensors::new(),
            cpu,
            memory: Arc::new(read_memory_info()),
            gpu: LinuxGpuTracker::new(),
            round: 0,
            disks: Vec::new(),
            nics: Vec::new(),
            prev_instant: None,
            prev_disks: HashMap::new(),
            prev_nics: HashMap::new(),
            prev_energy: read_package_energy(),
        }
    }

    fn sample_disks(&mut self, elapsed: Option<f64>) -> Vec<DiskStats> {
        if self.round.is_multiple_of(LIST_EVERY) {
            self.disks = list_disks();
            for disk in &mut self.disks {
                disk.temperature = disk
                    .thermometer
                    .as_ref()
                    .and_then(|dir| read_celsius(dir.join("temp1_input")));
            }
        }
        let now = parse_diskstats();
        let stats = self
            .disks
            .iter()
            .map(|disk| {
                let rates = match (
                    self.prev_disks.get(&disk.name),
                    now.get(&disk.name),
                    elapsed,
                ) {
                    (Some(before), Some(now), Some(secs)) => Some(DiskRates::of(before, now, secs)),
                    _ => None,
                };
                DiskStats {
                    info: disk.info.clone(),
                    active: rates.map(|r| r.active),
                    read: rates.map(|r| r.read),
                    write: rates.map(|r| r.write),
                    response_ms: rates.map(|r| r.response_ms),
                    temperature: disk.temperature,
                    temperature_warning: disk.warning,
                    performance_volumes: None,
                }
            })
            .collect();
        self.prev_disks = now;
        stats
    }

    fn sample_nics(&mut self, elapsed: Option<f64>) -> Vec<NicStats> {
        if self.round.is_multiple_of(LIST_EVERY) {
            self.nics = list_nics();
        }
        let now = parse_proc_net_dev();
        let stats = self
            .nics
            .iter()
            .filter_map(|info| {
                let current = now.get(&info.name)?;
                let (rx, tx) = match (self.prev_nics.get(&info.name), elapsed) {
                    (Some(before), Some(secs)) => (
                        (current.rx.saturating_sub(before.rx) as f64 / secs).round() as u64,
                        (current.tx.saturating_sub(before.tx) as f64 / secs).round() as u64,
                    ),
                    _ => (0, 0),
                };
                Some(NicStats {
                    info: info.clone(),
                    rx,
                    tx,
                })
            })
            .collect();
        self.prev_nics = now;
        stats
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DiskRates {
    read: u64,
    write: u64,
    active: f32,
    response_ms: f32,
}

impl DiskRates {
    fn of(before: &DiskSample, now: &DiskSample, secs: f64) -> Self {
        // The kernel counts in these units whatever the drive's own are.
        const SECTOR: f64 = 512.0;
        let since = |now: u64, before: u64| now.saturating_sub(before) as f64;
        let requests = since(now.reads_completed, before.reads_completed)
            + since(now.writes_completed, before.writes_completed);
        let waited = since(now.read_ms, before.read_ms) + since(now.write_ms, before.write_ms);
        Self {
            read: (since(now.sectors_read, before.sectors_read) * SECTOR / secs).round() as u64,
            write: (since(now.sectors_written, before.sectors_written) * SECTOR / secs).round()
                as u64,
            active: (since(now.io_ms, before.io_ms) / (secs * 10.0)).min(100.0) as f32,
            response_ms: if requests > 0.0 {
                (waited / requests) as f32
            } else {
                0.0
            },
        }
    }
}

impl Default for LinuxHardwareSource {
    fn default() -> Self {
        Self::new()
    }
}

impl HardwareSource for LinuxHardwareSource {
    fn sample(&mut self, busy_gpus: &[u64]) -> Hardware {
        let now = Instant::now();
        let elapsed = self
            .prev_instant
            .replace(now)
            .map(|before| now.saturating_duration_since(before).as_secs_f64())
            .filter(|secs| *secs > 0.01);
        let (cpu_mhz, core_mhz) = read_core_clocks(&self.cpu);
        let disks = self.sample_disks(elapsed);
        let nics = self.sample_nics(elapsed);
        self.round = self.round.wrapping_add(1);

        let mut power = CpuPower::default();
        let energy = read_package_energy();
        if let (Some(before), Some(now), Some(secs)) = (self.prev_energy, energy, elapsed) {
            // The counter starts over now and then; that interval has no reading.
            power.package = now
                .checked_sub(before)
                .map(|used| (used as f64 / 1e6 / secs) as f32)
                .filter(|watts| (0.0..=2000.0).contains(watts));
        }
        self.prev_energy = energy;

        Hardware {
            cpu: self.cpu.clone(),
            cpu_mhz,
            core_mhz,
            cpu_sensors: self.sensors.sample(power.package),
            power,
            memory: self.memory.clone(),
            disks,
            nics,
            gpus: self.gpu.sample_gpus(busy_gpus),
            batteries: read_batteries(),
            ..Hardware::default()
        }
    }

    fn gpu_node_engine(&self, luid: u64, node: u32) -> Option<usize> {
        self.gpu.engine_index(luid, node)
    }

    fn refresh_gpus(&mut self, _unknown: &HashSet<u64>) {}

    fn gpu_adapters(&self) -> GpuAdapters {
        GpuAdapters::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processors_are_named_on_x86_and_arm() {
        let intel = parse_cpuinfo(
            "processor\t: 0\nvendor_id\t: GenuineIntel\ncpu family\t: 6\nmodel\t\t: 142\n\
             model name\t: Intel(R) Core(TM) i7-8550U CPU @ 1.80GHz\nmicrocode\t: 0xf4\n\
             flags\t\t: sse sse2 pni vmx avx2\n\nprocessor\t: 1\n",
        );
        assert_eq!((intel.family, intel.model), (6, 142));
        assert_eq!(intel.microcode, Some(0xf4));
        assert_eq!(intel.instructions, ["SSE", "SSE2", "SSE3", "AVX2"]);
        assert!(intel.virtualization);
        let arm = parse_cpuinfo(
            "processor\t: 0\nFeatures\t: fp asimd atomics\nCPU implementer\t: 0x41\n\
             CPU part\t: 0xd0c\n",
        );
        assert_eq!(arm.name, "Neoverse-N1");
        assert_eq!(arm.instructions, ["NEON", "LSE"]);
    }

    #[test]
    fn disk_counters_become_rates() {
        let before = DiskSample::default();
        let now = DiskSample {
            reads_completed: 10,
            sectors_read: 4096,
            read_ms: 30,
            writes_completed: 10,
            sectors_written: 8192,
            write_ms: 70,
            io_ms: 500,
        };
        let rates = DiskRates::of(&before, &now, 2.0);
        assert_eq!((rates.read, rates.write), (1 << 20, 2 << 20));
        assert_eq!((rates.active, rates.response_ms), (25.0, 5.0));
    }

    /// Every instruction name must be one other parts of Argus can read back.
    #[test]
    fn instruction_names_are_known() {
        for (_, name) in INSTRUCTIONS {
            assert!(
                crate::serde_intern::CPU_INSTRUCTIONS.contains(name),
                "{name}"
            );
        }
    }
}

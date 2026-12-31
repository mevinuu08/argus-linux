//! Graphics use by process, from the counters the kernel keeps for every open
//! graphics device (`/proc/<pid>/fdinfo`, `drm-usage-stats`). They need no
//! rights beyond being the same user, and cover AMD, Intel and open drivers.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::gpu_process::{ProcessGpu, ProcessGpuEngine};

/// Which processes have a device open is looked up again after this many samples.
const RESCAN_EVERY: u64 = 10;

/// The engines Argus names, in the order `GpuInfo::engines` lists them.
pub(super) const ENGINES: [&str; 6] = [
    "3D",
    "Compute",
    "Copy",
    "Video Decode",
    "Video Encode",
    "Video Processing",
];

fn engine(name: &str) -> Option<u32> {
    Some(match name {
        "gfx" | "render" | "rcs" | "gpu" => 0,
        "compute" | "ccs" => 1,
        "dma" | "copy" | "bcs" => 2,
        // Intel's video engines decode and encode.
        "dec" | "video" | "vcs" | "jpeg" => 3,
        "enc" | "enc_1" => 4,
        "video-enhance" | "vecs" => 5,
        _ => return None,
    })
}

/// The number Argus gives a card, from its PCI address `0000:03:00.0`.
pub(super) fn adapter_id(address: &str) -> Option<u64> {
    let (domain, rest) = address.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (device, function) = rest.split_once('.')?;
    let part = |text| u64::from_str_radix(text, 16).ok();
    // One above the address, so that no card is number zero.
    Some((part(domain)? << 16 | part(bus)? << 8 | part(device)? << 3 | part(function)?) + 1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Busy {
    /// Time, or cycles when `total` is given.
    used: u64,
    total: Option<u64>,
    capacity: u32,
}

/// One client: a process's use of one card. Several descriptors can stand
/// for the same client, which counts once.
#[derive(Clone, Debug, Default, PartialEq)]
struct Client {
    adapter: u64,
    id: u64,
    engines: [Option<Busy>; ENGINES.len()],
    vram: Option<u64>,
    /// System memory in use by the card, and the part of it other clients
    /// have open too.
    system: Option<u64>,
    system_shared: u64,
}

fn bytes(value: &str) -> Option<u64> {
    let mut parts = value.split_ascii_whitespace();
    let number: u64 = parts.next()?.parse().ok()?;
    let scale = match parts.next() {
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        _ => 1,
    };
    number.checked_mul(scale)
}

/// Whether a driver's memory region is the computer's own memory: `system0`
/// (i915), `system` and `gtt` (xe), `gtt` (amdgpu), `memory` (most others).
fn system_region(name: &str) -> bool {
    name.starts_with("system") || matches!(name, "gtt" | "memory")
}

/// System memory a card uses for all its clients. What several have open,
/// such as a window's picture that the desktop draws too, is in the figures
/// of each: it counts once, as far as the client with the most of it tells.
fn system_memory<'a>(clients: impl Iterator<Item = &'a Client>) -> HashMap<u64, u64> {
    let mut cards: HashMap<u64, (u64, u64)> = HashMap::new();
    for client in clients {
        let Some(resident) = client.system else {
            continue;
        };
        let shared = client.system_shared.min(resident);
        let (own, common) = cards.entry(client.adapter).or_default();
        *own += resident - shared;
        *common = (*common).max(shared);
    }
    cards
        .into_iter()
        .map(|(card, (own, common))| (card, own + common))
        .collect()
}

fn parse(text: &str) -> Option<Client> {
    let mut client = Client::default();
    let mut capacity = [1u32; ENGINES.len()];
    let mut resident = None;
    let mut allocated = None;
    let mut system_allocated = None;
    for line in text.lines() {
        let Some((key, value)) = line
            .strip_prefix("drm-")
            .and_then(|line| line.split_once(':'))
        else {
            continue;
        };
        let value = value.trim();
        let number = || value.split(' ').next()?.parse::<u64>().ok();
        if key == "pdev" {
            client.adapter = adapter_id(value)?;
        } else if key == "client-id" {
            client.id = number()?;
        } else if let Some(name) = key.strip_prefix("engine-capacity-") {
            if let Some(at) = engine(name) {
                capacity[at as usize] = number()?.clamp(1, 64) as u32;
            }
        } else if let Some(name) = key.strip_prefix("engine-") {
            if let Some(at) = engine(name) {
                client.engines[at as usize].get_or_insert_default().used += number()?;
            }
        } else if let Some(name) = key.strip_prefix("total-cycles-") {
            if let Some(at) = engine(name) {
                client.engines[at as usize].get_or_insert_default().total = number();
            }
        } else if let Some(name) = key.strip_prefix("cycles-") {
            if let Some(at) = engine(name) {
                client.engines[at as usize].get_or_insert_default().used += number()?;
            }
        } else if key.starts_with("resident-vram") || key.starts_with("resident-local") {
            resident = Some(resident.unwrap_or(0) + bytes(value)?);
        } else if key == "memory-vram" {
            allocated = bytes(value);
        } else if let Some(region) = key.strip_prefix("resident-")
            && system_region(region)
        {
            client.system = Some(client.system.unwrap_or(0) + bytes(value)?);
        } else if let Some(region) = key.strip_prefix("shared-")
            && system_region(region)
        {
            client.system_shared += bytes(value)?;
        } else if key == "memory-gtt" {
            system_allocated = bytes(value);
        }
    }
    if client.adapter == 0 {
        return None;
    }
    for (engine, capacity) in client.engines.iter_mut().zip(capacity) {
        if let Some(engine) = engine {
            engine.capacity = capacity;
        }
    }
    client.vram = resident.or(allocated);
    client.system = client.system.or(system_allocated);
    Some(client)
}

/// Percent of an engine used between two readings.
fn load(before: Busy, now: Busy, elapsed_ns: f64) -> f32 {
    let used = now.used.saturating_sub(before.used) as f64;
    let whole = match (before.total, now.total) {
        (Some(before), Some(now)) => now.saturating_sub(before) as f64,
        _ => elapsed_ns,
    } * f64::from(now.capacity.max(1));
    if whole <= 0.0 {
        return 0.0;
    }
    (used / whole * 100.0).clamp(0.0, 100.0) as f32
}

/// Reads the counters of every process that has a graphics device open.
#[derive(Default)]
pub(super) struct Clients {
    /// `fdinfo` files by process.
    open: HashMap<u32, Vec<PathBuf>>,
    known: HashSet<u32>,
    previous: HashMap<(u64, u64), Client>,
    read_at: Option<Instant>,
    round: u64,
    memory: bool,
    system: HashMap<u64, u64>,
}

/// Descriptors of a process that are graphics devices.
fn devices(pid: u32) -> Vec<PathBuf> {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            fs::read_link(entry.path()).is_ok_and(|target| target.starts_with("/dev/dri"))
        })
        .map(|entry| {
            let mut path = PathBuf::from(format!("/proc/{pid}/fdinfo"));
            path.push(entry.file_name());
            path
        })
        .collect()
}

impl Clients {
    /// Whether any driver reports how much of a card's memory a process has.
    pub(super) fn reports_memory(&self) -> bool {
        self.memory
    }

    /// System memory in use by each card, from the clients this user may see.
    pub(super) fn system_memory(&self) -> &HashMap<u64, u64> {
        &self.system
    }

    fn find(&mut self) {
        let mut alive = HashSet::with_capacity(self.known.len() + 16);
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            alive.insert(pid);
            // A device is usually opened a moment after the start, which the
            // rotation notices.
            if self.known.contains(&pid)
                && !(u64::from(pid) + self.round).is_multiple_of(RESCAN_EVERY)
            {
                continue;
            }
            let found = devices(pid);
            if found.is_empty() {
                self.open.remove(&pid);
            } else {
                self.open.insert(pid, found);
            }
        }
        self.open.retain(|pid, _| alive.contains(pid));
        self.known = alive;
    }

    pub(super) fn sample(&mut self) -> HashMap<u32, ProcessGpu> {
        // Without a card there is nothing to look for.
        if self.round == 0 && !std::path::Path::new("/dev/dri").exists() {
            return HashMap::new();
        }
        self.round += 1;
        self.find();
        let now = Instant::now();
        let elapsed_ns = self
            .read_at
            .replace(now)
            .map(|before| now.duration_since(before).as_nanos() as f64);
        let mut usage: HashMap<u32, ProcessGpu> = HashMap::new();
        let mut current = HashMap::with_capacity(self.previous.len());
        for (&pid, files) in &self.open {
            for file in files {
                let Some(client) = fs::read_to_string(file).ok().and_then(|text| parse(&text))
                else {
                    continue;
                };
                let key = (client.adapter, client.id);
                if current.contains_key(&key) {
                    continue;
                }
                let process = usage.entry(pid).or_default();
                if let Some(vram) = client.vram {
                    self.memory = true;
                    process.dedicated = Some(process.dedicated.unwrap_or(0) + vram);
                }
                if let Some(system) = client.system {
                    process.shared = Some(process.shared.unwrap_or(0) + system);
                }
                if let (Some(before), Some(elapsed_ns)) = (self.previous.get(&key), elapsed_ns) {
                    add_engines(process, before, &client, elapsed_ns);
                }
                current.insert(key, client);
            }
        }
        self.system = system_memory(current.values());
        self.previous = current;
        usage
    }
}

fn add_engines(process: &mut ProcessGpu, before: &Client, now: &Client, elapsed_ns: f64) {
    for (node, (before, engine)) in before.engines.iter().zip(&now.engines).enumerate() {
        let (Some(before), Some(engine)) = (before, engine) else {
            continue;
        };
        let util = load(*before, *engine, elapsed_ns);
        if util == 0.0 {
            continue;
        }
        let node = node as u32;
        match process
            .engines
            .iter_mut()
            .find(|e| e.luid == now.adapter && e.node == node)
        {
            Some(engine) => engine.util = (engine.util + util).min(100.0),
            None => process.engines.push(ProcessGpuEngine {
                luid: now.adapter,
                physical: 0,
                node,
                name: Arc::from(ENGINES[node as usize]),
                util,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMD: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t42\ndrm-pdev:\t0000:03:00.0\ndrm-memory-vram:\t2048 KiB\ndrm-resident-vram:\t1024 KiB\ndrm-engine-gfx:\t500000000 ns\ndrm-engine-enc:\t0 ns\n";
    const XE: &str = "drm-driver:\txe\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-cycles-rcs:\t250\ndrm-total-cycles-rcs:\t1000\ndrm-engine-capacity-vcs:\t2\ndrm-cycles-vcs:\t100\ndrm-total-cycles-vcs:\t1000\n";

    #[test]
    fn reads_time_and_memory_of_a_client() {
        let client = parse(AMD).unwrap();
        assert_eq!(Some(client.adapter), adapter_id("0000:03:00.0"));
        assert_eq!((client.id, client.vram), (42, Some(1 << 20)));
        assert_eq!(client.engines[0].unwrap().used, 500_000_000);
        let mut later = client.clone();
        later.engines[0].as_mut().unwrap().used += 250_000_000;
        let mut process = ProcessGpu::default();
        add_engines(&mut process, &client, &later, 1e9);
        assert_eq!(process.engines.len(), 1);
        assert_eq!(
            (process.engines[0].node, process.engines[0].util),
            (0, 25.0)
        );
    }

    #[test]
    fn system_memory_counts_what_clients_share_once() {
        let intel = |id: u64, resident: u64, shared: u64| {
            parse(&format!(
                "drm-driver:\ti915\ndrm-client-id:\t{id}\ndrm-pdev:\t0000:00:02.0\n\
                 drm-total-system0:\t900 MiB\ndrm-shared-system0:\t{shared} MiB\n\
                 drm-active-system0:\t0\ndrm-resident-system0:\t{resident} MiB\n\
                 drm-purgeable-system0:\t1 MiB\ndrm-resident-stolen-system0:\t0\n"
            ))
            .unwrap()
        };
        let clients = [intel(1, 300, 120), intel(2, 100, 80), intel(3, 10, 40)];
        assert_eq!(clients[0].system, Some(300 << 20));
        assert_eq!(clients[0].vram, None);
        let card = adapter_id("0000:00:02.0").unwrap();
        // 180 + 20 + 0 of their own, and the 120 the first has in common.
        assert_eq!(system_memory(clients.iter())[&card], 320 << 20);
        let amd = parse("drm-pdev:\t0000:03:00.0\ndrm-memory-gtt:\t64 KiB\n").unwrap();
        assert_eq!(amd.system, Some(64 << 10));
        assert!(system_memory([parse(AMD).unwrap()].iter()).is_empty());
    }

    #[test]
    fn cycles_are_compared_with_the_cards_own_clock() {
        let before = parse(XE).unwrap();
        let mut now = before.clone();
        now.engines[0] = Some(Busy {
            used: 750,
            total: Some(2000),
            capacity: 1,
        });
        now.engines[3] = Some(Busy {
            used: 1100,
            total: Some(2000),
            capacity: 2,
        });
        assert_eq!(before.engines[3].unwrap().capacity, 2);
        let mut process = ProcessGpu::default();
        add_engines(&mut process, &before, &now, 1.0);
        let util: Vec<_> = process.engines.iter().map(|e| (e.node, e.util)).collect();
        assert_eq!(util, [(0, 50.0), (3, 50.0)]);
    }

    #[test]
    fn other_descriptors_are_not_clients() {
        assert_eq!(parse("pos:\t0\nflags:\t02\n"), None);
        assert_ne!(adapter_id("0000:00:00.0"), Some(0));
        assert_eq!(adapter_id("platform"), None);
    }
}

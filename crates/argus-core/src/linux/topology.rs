//! Which logical processors share a core, a package and a cache, from
//! `/sys/devices/system/cpu`. `/proc/cpuinfo` leaves this out on ARM.

use std::collections::BTreeMap;
use std::path::Path;

use crate::hardware::CpuThread;

/// Parses a kernel processor list such as `0-3,8,10-11`.
pub(super) fn parse_list(text: &str) -> Vec<u32> {
    let mut all = Vec::new();
    for part in text.trim().split(',').filter(|part| !part.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(first), Ok(last)) = (first.parse::<u32>(), last.parse::<u32>())
            && last >= first
            && last - first < 8192
        {
            all.extend(first..=last);
        }
    }
    all
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Topology {
    pub threads: Vec<CpuThread>,
    pub cores: u32,
    pub sockets: u32,
    pub performance_cores: u32,
    pub efficiency_cores: u32,
    /// Bytes over the whole computer, each cache counted once.
    pub caches: [u64; 3],
}

fn read(path: impl AsRef<Path>) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn cache_size(text: &str) -> Option<u64> {
    let (number, unit) = match text.trim().strip_suffix(['K', 'M', 'G']) {
        Some(number) => (number, text.trim().as_bytes().last().copied()),
        None => (text.trim(), None),
    };
    let scale = match unit {
        Some(b'K') => 1 << 10,
        Some(b'M') => 1 << 20,
        Some(b'G') => 1 << 30,
        _ => 1,
    };
    number.parse::<u64>().ok()?.checked_mul(scale)
}

/// Processors the kernel puts among the slower ones: Intel's own list, or on
/// ARM those with less than the full capacity.
fn efficient(sys: &Path, online: &[u32]) -> Vec<u32> {
    if let Some(list) = read(sys.join("cpu_atom/cpus")) {
        return parse_list(&list);
    }
    let capacity = |cpu: u32| {
        read(sys.join(format!("system/cpu/cpu{cpu}/cpu_capacity")))?
            .parse::<u32>()
            .ok()
    };
    let all: Vec<_> = online
        .iter()
        .filter_map(|&cpu| Some((cpu, capacity(cpu)?)))
        .collect();
    let smallest = all.iter().map(|&(_, c)| c).min().unwrap_or(0);
    let largest = all.iter().map(|&(_, c)| c).max().unwrap_or(0);
    // Cores of one kind can differ by a few percent.
    if smallest * 4 >= largest * 3 {
        return Vec::new();
    }
    all.iter()
        .filter(|&&(_, c)| c * 4 < largest * 3)
        .map(|&(cpu, _)| cpu)
        .collect()
}

/// `sys` is `/sys/devices`; None where the kernel does not say.
pub(super) fn discover(sys: &Path) -> Option<Topology> {
    let online = parse_list(&read(sys.join("system/cpu/online"))?);
    let efficient = efficient(sys, &online);
    let mut cores: BTreeMap<(u32, Vec<u32>), u32> = BTreeMap::new();
    let mut packages = std::collections::BTreeSet::new();
    let mut caches: BTreeMap<(u32, String, Vec<u32>), u64> = BTreeMap::new();
    let mut slow_cores = std::collections::BTreeSet::new();
    let mut topology = Topology::default();
    for &cpu in &online {
        let dir = sys.join(format!("system/cpu/cpu{cpu}"));
        // The package of an ARM board without one reads -1.
        let package = read(dir.join("topology/physical_package_id"))
            .and_then(|id| id.parse::<i64>().ok())
            .map_or(0, |id| id.max(0) as u32);
        let siblings = read(dir.join("topology/thread_siblings_list"))
            .map(|list| parse_list(&list))
            .filter(|list| list.contains(&cpu))
            .unwrap_or_else(|| vec![cpu]);
        packages.insert(package);
        let next = cores.len() as u32;
        let core = *cores.entry((package, siblings)).or_insert(next);
        let slow = efficient.contains(&cpu);
        if slow {
            slow_cores.insert(core);
        }
        topology.threads.push(CpuThread {
            group: 0,
            processor: cpu.min(u32::from(u8::MAX)) as u8,
            core,
            efficient: slow,
            low_power: false,
            l3: None,
        });
        for index in 0..8 {
            let cache = dir.join(format!("cache/index{index}"));
            let Some(level) = read(cache.join("level")).and_then(|l| l.parse().ok()) else {
                break;
            };
            let size = read(cache.join("size")).and_then(|size| cache_size(&size));
            let shared = read(cache.join("shared_cpu_list")).map(|list| parse_list(&list));
            if let (Some(size), Some(shared)) = (size, shared) {
                let kind = read(cache.join("type")).unwrap_or_default();
                caches.insert((level, kind, shared), size);
            }
        }
    }
    for ((level, _, _), size) in caches {
        if let Some(total) = topology.caches.get_mut(level as usize - 1) {
            *total += size;
        }
    }
    topology.cores = cores.len() as u32;
    topology.sockets = packages.len() as u32;
    if !slow_cores.is_empty() && (slow_cores.len() as u32) < topology.cores {
        topology.efficiency_cores = slow_cores.len() as u32;
        topology.performance_cores = topology.cores - topology.efficiency_cores;
    }
    (topology.cores > 0).then_some(topology)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn processor_lists_expand() {
        assert_eq!(parse_list("0-3,8,10-11\n"), [0, 1, 2, 3, 8, 10, 11]);
        assert!(parse_list("\n").is_empty());
        assert!(parse_list("9-2").is_empty());
    }

    fn write(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// One hyper-threaded performance core and two efficiency cores sharing
    /// a level-2 cache, as on Intel hybrid processors.
    #[test]
    fn hybrid_cores_and_shared_caches_count_once() {
        let root = std::env::temp_dir().join(format!("argus-topology-{}", std::process::id()));
        write(&root, "system/cpu/online", "0-3\n");
        write(&root, "cpu_atom/cpus", "2-3\n");
        for (cpu, siblings, l2) in [
            (0, "0-1", "0-1"),
            (1, "0-1", "0-1"),
            (2, "2", "2-3"),
            (3, "3", "2-3"),
        ] {
            let dir = format!("system/cpu/cpu{cpu}");
            write(&root, &format!("{dir}/topology/physical_package_id"), "0\n");
            write(
                &root,
                &format!("{dir}/topology/thread_siblings_list"),
                siblings,
            );
            for (index, level, kind, size, shared) in [
                (0, "1", "Data", "48K", siblings),
                (1, "1", "Instruction", "32K", siblings),
                (2, "2", "Unified", "2048K", l2),
                (3, "3", "Unified", "12M", "0-3"),
            ] {
                let cache = format!("{dir}/cache/index{index}");
                write(&root, &format!("{cache}/level"), level);
                write(&root, &format!("{cache}/type"), kind);
                write(&root, &format!("{cache}/size"), size);
                write(&root, &format!("{cache}/shared_cpu_list"), shared);
            }
        }
        let topology = discover(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!((topology.cores, topology.sockets), (3, 1));
        assert_eq!(
            (topology.performance_cores, topology.efficiency_cores),
            (1, 2)
        );
        assert_eq!(topology.caches, [3 * 80 << 10, 4 << 20, 12 << 20]);
        assert_eq!(topology.threads[1].core, topology.threads[0].core);
        assert!(topology.threads[2].efficient && !topology.threads[0].efficient);
    }
}

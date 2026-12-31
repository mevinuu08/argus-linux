//! Graphics cards: what the open drivers publish in `/sys/class/drm` and
//! `hwmon`, and NVIDIA's own library (NVML) for its driver. Readings nobody
//! publishes stay absent.
//!
//! Asking the driver of a second graphics card keeps it awake, which costs a
//! laptop hours of battery. A suspended card is never asked, and an idle one
//! only now and then, so that it can fall asleep (`Rest`).

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor, TemperatureThreshold};
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::{Device, Nvml};

use super::drm::{ENGINES, adapter_id};
use super::pci;
use crate::gpu_process::{ProcessGpu, ProcessGpuEngine};
use crate::hardware::{GpuInfo, GpuPowerSource, GpuStats, GpuUtilSource};

/// Cards come and go with docks; the list is read again after this many samples.
const LIST_EVERY: u32 = 30;

fn read_trimmed(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_u64(path: impl AsRef<Path>) -> Option<u64> {
    read_trimmed(path)?.parse().ok()
}

fn read_hex(path: impl AsRef<Path>) -> Option<u16> {
    u16::from_str_radix(read_trimmed(path)?.trim_start_matches("0x"), 16).ok()
}

/// NVIDIA's library, loaded once a card of theirs is awake.
fn nvml() -> Option<&'static Nvml> {
    static NVML: OnceLock<Option<Nvml>> = OnceLock::new();
    NVML.get_or_init(|| {
        // The name without a number belongs to the developer package.
        ["libnvidia-ml.so.1", "libnvidia-ml.so"]
            .into_iter()
            .find_map(|name| Nvml::builder().lib_path(OsStr::new(name)).init().ok())
    })
    .as_ref()
}

fn suspended(device: &Path) -> bool {
    read_trimmed(device.join("power/runtime_status")).as_deref() == Some("suspended")
}

/// Whether a card may be asked now.
#[derive(Default)]
struct Rest {
    idle: u32,
    until: Option<Instant>,
}

impl Rest {
    /// Readings without work before the card is left alone, and for how long.
    /// Drivers suspend a card after five to ten seconds without use.
    const IDLE_READINGS: u32 = 5;
    const PAUSE: Duration = Duration::from_secs(20);

    fn resting(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }

    fn note(&mut self, idle: bool, may_sleep: bool, now: Instant) {
        self.until = None;
        self.idle = if idle && may_sleep { self.idle + 1 } else { 0 };
        if self.idle > Self::IDLE_READINGS {
            self.until = Some(now + Self::PAUSE);
        }
    }
}

/// Second cards of laptops: the kernel may power them down, and the screen
/// does not depend on them.
fn may_sleep(device: &Path) -> bool {
    read_trimmed(device.join("power/control")).as_deref() == Some("auto")
        && read_u64(device.join("boot_vga")) == Some(0)
}

struct Card {
    id: u64,
    /// PCI address, for cards that have one.
    address: Option<String>,
    device: PathBuf,
    /// `/sys/class/drm/card0`
    drm: Option<PathBuf>,
    driver: String,
    info: Arc<GpuInfo>,
    /// Indices into `drm::ENGINES` of `info.engines`.
    engines: &'static [usize],
    /// NVIDIA's own name and limits are in `info`.
    described: bool,
    rest: Rest,
    last: Option<GpuStats>,
}

fn engines_of(driver: &str) -> &'static [usize] {
    match driver {
        "amdgpu" => &[0, 1, 2, 3, 4],
        "nvidia" => &[0, 3, 4],
        "i915" | "xe" => &[0, 1, 2, 3, 5],
        _ => &[0],
    }
}

/// Drivers that count the use of a card by process, from which its total
/// follows where they give none themselves.
fn counts_by_process(driver: &str) -> bool {
    matches!(
        driver,
        "amdgpu" | "i915" | "xe" | "msm" | "panfrost" | "panthor" | "v3d" | "etnaviv"
    )
}

/// How much of the computer's memory a card without an own figure may use:
/// what the kernel's graphics memory manager allows `xe`, all of it for the
/// others.
fn system_limit(driver: &str) -> Option<u64> {
    if !counts_by_process(driver) {
        return None;
    }
    let limit = (driver == "xe")
        .then(|| read_u64("/sys/module/ttm/parameters/pages_limit"))
        .flatten()
        .map(|pages| pages.saturating_mul(super::page_size_bytes()));
    limit.or_else(super::system::memory_total)
}

impl Card {
    fn new(address: Option<String>, device: PathBuf, drm: Option<PathBuf>) -> Option<Self> {
        let driver = fs::read_link(device.join("driver"))
            .ok()
            .and_then(|path| Some(path.file_name()?.to_str()?.to_owned()))?;
        let id = address.as_deref().and_then(adapter_id).or_else(|| {
            let number = drm.as_ref()?.file_name()?.to_str()?.strip_prefix("card")?;
            Some((1 << 40) + number.parse::<u64>().ok()?)
        })?;
        let vendor = read_hex(device.join("vendor")).unwrap_or(0);
        let name = read_hex(device.join("device"))
            .and_then(|model| {
                let revision = read_hex(device.join("revision")).unwrap_or(0);
                pci::card_name(vendor, model, revision)
            })
            .unwrap_or_else(|| match vendor {
                0x1002 => "AMD Radeon Graphics".into(),
                0x10de => "NVIDIA Graphics".into(),
                0x8086 => "Intel Graphics".into(),
                _ => driver.clone(),
            });
        let kernel = read_trimmed("/proc/sys/kernel/osrelease").unwrap_or_default();
        let engines = engines_of(&driver);
        let info = Arc::new(GpuInfo {
            id: id.to_string(),
            history_id: Some(address.clone().unwrap_or_else(|| id.to_string())),
            name,
            reported_name: None,
            dedicated_total: read_u64(device.join("mem_info_vram_total")).unwrap_or(0),
            shared_total: read_u64(device.join("mem_info_gtt_total"))
                .or_else(|| system_limit(&driver))
                .unwrap_or(0),
            engines: engines.iter().map(|&at| ENGINES[at].to_owned()).collect(),
            temperature_max: hwmon(&device)
                .and_then(|dir| read_u64(dir.join("temp1_crit")))
                .map(|milli| milli as f32 / 1000.0),
            // The readings Argus adds for these on Windows come from its
            // service there.
            intel_integrated: false,
            driver_version: Some(format!("{driver} · Linux {kernel}")),
            driver_date: None,
            direct_x: None,
        });
        Some(Self {
            id,
            address,
            device,
            drm,
            driver,
            info,
            engines,
            described: false,
            rest: Rest::default(),
            last: None,
        })
    }

    fn sample(&mut self, busy: bool, now: Instant) -> GpuStats {
        if suspended(&self.device) {
            self.rest = Rest::default();
            self.last = None;
            return GpuStats {
                info: self.info.clone(),
                util_source: GpuUtilSource::Driver,
                engines: vec![0.0; self.engines.len()],
                dedicated_used: read_u64(self.device.join("mem_info_vram_used")).unwrap_or(0),
                low_power: true,
                ..GpuStats::default()
            };
        }
        if let Some(last) = &self.last
            && !busy
            && self.rest.resting(now)
        {
            return last.clone();
        }
        let mut stats = if self.driver == "nvidia" {
            self.read_nvidia()
        } else {
            self.read_files(busy)
        };
        stats.power = match (stats.board_power, stats.board_power_limit) {
            (Some(watts), Some(limit)) if limit > 1.0 => {
                Some((watts / limit * 100.0).clamp(0.0, 200.0))
            }
            _ => None,
        };
        self.rest
            .note(!busy && stats.util == 0.0, may_sleep(&self.device), now);
        self.last = Some(stats.clone());
        stats
    }

    fn read_files(&self, busy: bool) -> GpuStats {
        let file = |name: &str| read_u64(self.device.join(name));
        let sensors = hwmon(&self.device);
        let sensor = |name: &str| read_u64(sensors.as_ref()?.join(name));
        let watts = |name: &str| {
            sensor(name)
                .map(|microwatts| microwatts as f32 / 1e6)
                .filter(|watts| (0.0..=2000.0).contains(watts))
        };
        let util = file("gpu_busy_percent").filter(|percent| *percent <= 100);
        let (clock_mhz, clock_max_mhz) = self.clocks(busy);
        let board_power = watts("power1_average").or_else(|| watts("power1_input"));
        GpuStats {
            info: self.info.clone(),
            util: util.unwrap_or(0) as f32,
            util_source: match util {
                Some(_) => GpuUtilSource::Driver,
                None if counts_by_process(&self.driver) => GpuUtilSource::Process,
                None => GpuUtilSource::Unavailable,
            },
            engines: vec![0.0; self.engines.len()],
            dedicated_used: file("mem_info_vram_used").unwrap_or(0),
            shared_used: file("mem_info_gtt_used").unwrap_or(0),
            temperature: sensor("temp1_input")
                .map(|milli| milli as f32 / 1000.0)
                .filter(|celsius| (1.0..=150.0).contains(celsius)),
            fan_rpm: sensor("fan1_input").and_then(|rpm| u32::try_from(rpm).ok()),
            board_power,
            board_power_limit: watts("power1_cap").filter(|watts| *watts >= 1.0),
            clock_mhz: sensor("freq1_input")
                .map(|hertz| hertz as f32 / 1e6)
                .or(clock_mhz),
            clock_max_mhz,
            voltage_mv: sensor("in0_input").and_then(|mv| u32::try_from(mv).ok()),
            memory_clock_mhz: sensor("freq2_input").map(|hertz| hertz as f32 / 1e6),
            ..GpuStats::default()
        }
    }

    /// Current and highest clock of the first engine group, MHz.
    fn clocks(&self, busy: bool) -> (Option<f32>, Option<f32>) {
        let first = |paths: &[PathBuf]| paths.iter().find_map(read_u64).map(|mhz| mhz as f32);
        let drm = self.drm.as_deref().unwrap_or(&self.device);
        let xe = self.device.join("tile0/gt0/freq0");
        let actual = first(&[drm.join("gt_act_freq_mhz"), xe.join("act_freq")]);
        let requested = || first(&[drm.join("gt_cur_freq_mhz"), xe.join("cur_freq")]);
        let current = running_clock(actual, requested, busy);
        let highest = first(&[drm.join("gt_max_freq_mhz"), xe.join("max_freq")])
            .or_else(|| amd_highest(&read_trimmed(self.device.join("pp_dpm_sclk"))?));
        (current, highest)
    }

    fn read_nvidia(&mut self) -> GpuStats {
        let device = self
            .address
            .as_deref()
            .and_then(|address| nvml()?.device_by_pci_bus_id(address).ok());
        let Some(device) = device else {
            return GpuStats {
                info: self.info.clone(),
                util_source: GpuUtilSource::Unavailable,
                engines: vec![0.0; self.engines.len()],
                ..GpuStats::default()
            };
        };
        if !self.described {
            self.described = true;
            let mut info = (*self.info).clone();
            if let Ok(name) = device.name() {
                info.name = name;
            }
            info.dedicated_total = device.memory_info().map_or(0, |memory| memory.total);
            info.temperature_max = device
                .temperature_threshold(TemperatureThreshold::Slowdown)
                .ok()
                .map(|celsius| celsius as f32);
            if let Some(version) = nvml().and_then(|nvml| nvml.sys_driver_version().ok()) {
                info.driver_version = Some(version);
            }
            self.info = Arc::new(info);
        }
        let core = device
            .utilization_rates()
            .ok()
            .map(|rates| (rates.gpu as f32).min(100.0));
        let codec = |used: Option<u32>| used.map_or(0.0, |used| (used as f32).min(100.0));
        let decode = codec(device.decoder_utilization().ok().map(|u| u.utilization));
        let encode = codec(device.encoder_utilization().ok().map(|u| u.utilization));
        let watts = |milliwatts: u32| milliwatts as f32 / 1000.0;
        let board_power = device.power_usage().ok().map(watts);
        GpuStats {
            info: self.info.clone(),
            util: core.unwrap_or(0.0).max(decode).max(encode),
            util_source: if core.is_some() {
                GpuUtilSource::Nvml
            } else {
                GpuUtilSource::Unavailable
            },
            engines: vec![core.unwrap_or(0.0), decode, encode],
            dedicated_used: device.memory_info().map_or(0, |memory| memory.used),
            temperature: device
                .temperature(TemperatureSensor::Gpu)
                .ok()
                .map(|celsius| celsius as f32),
            board_power,
            board_power_limit: device.enforced_power_limit().ok().map(watts),
            power_source: board_power.map(|_| GpuPowerSource::Nvml),
            clock_mhz: device.clock_info(Clock::Graphics).ok().map(|c| c as f32),
            clock_max_mhz: device
                .max_clock_info(Clock::Graphics)
                .ok()
                .map(|c| c as f32),
            memory_clock_mhz: device.clock_info(Clock::Memory).ok().map(|c| c as f32),
            ..GpuStats::default()
        }
    }
}

/// The last step of `0: 200Mhz\n1: 2124Mhz *`.
/// An Intel card rests between two pieces of work and reports 0 MHz then, which
/// is what a reading mostly meets while programs use a small part of it. For a
/// card in use, the clock it works at is the one the driver asked for.
fn running_clock(
    actual: Option<f32>,
    requested: impl FnOnce() -> Option<f32>,
    busy: bool,
) -> Option<f32> {
    match actual {
        Some(mhz) if mhz > 0.0 || !busy => Some(mhz),
        _ => requested().or(actual),
    }
}

fn amd_highest(steps: &str) -> Option<f32> {
    let (_, clock) = steps.lines().last()?.split_once(':')?;
    let digits = clock.trim_start();
    let end = digits.find(|c: char| !c.is_ascii_digit())?;
    digits[..end].parse().ok()
}

fn hwmon(device: &Path) -> Option<PathBuf> {
    fs::read_dir(device.join("hwmon"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .next()
}

fn is_address(name: &str) -> bool {
    adapter_id(name).is_some()
}

/// Every card once, in the order of its address.
fn list() -> Vec<Card> {
    let mut found: BTreeMap<String, (Option<String>, PathBuf, Option<PathBuf>)> = BTreeMap::new();
    for entry in fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let number = name.to_str().and_then(|name| name.strip_prefix("card"));
        if !number.is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())) {
            continue;
        }
        let Ok(device) = fs::canonicalize(entry.path().join("device")) else {
            continue;
        };
        // Some devices sit below their PCI function (virtio).
        let address = device
            .ancestors()
            .take(2)
            .filter_map(|path| path.file_name()?.to_str())
            .find(|name| is_address(name))
            .map(str::to_owned);
        let key = address
            .clone()
            .unwrap_or_else(|| name.to_string_lossy().into_owned());
        found.insert(key, (address, device, Some(entry.path())));
    }
    // NVIDIA's driver works without appearing among the display devices.
    for entry in fs::read_dir("/sys/bus/pci/drivers/nvidia")
        .into_iter()
        .flatten()
        .flatten()
    {
        if let (Ok(name), Ok(device)) = (
            entry.file_name().into_string(),
            fs::canonicalize(entry.path()),
        ) && is_address(&name)
        {
            found
                .entry(name.clone())
                .or_insert((Some(name), device, None));
        }
    }
    found
        .into_values()
        .filter_map(|(address, device, drm)| Card::new(address, device, drm))
        .collect()
}

#[derive(Default)]
pub struct LinuxGpuTracker {
    cards: Vec<Card>,
    round: u32,
}

impl LinuxGpuTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// `busy`: cards a process used in this round.
    pub fn sample_gpus(&mut self, busy: &[u64]) -> Vec<GpuStats> {
        if self.round.is_multiple_of(LIST_EVERY) {
            let mut known: HashMap<u64, Card> =
                self.cards.drain(..).map(|card| (card.id, card)).collect();
            self.cards = list()
                .into_iter()
                .map(|card| match known.remove(&card.id) {
                    Some(old) if old.driver == card.driver => old,
                    _ => card,
                })
                .collect();
        }
        self.round = self.round.wrapping_add(1);
        let now = Instant::now();
        self.cards
            .iter_mut()
            .map(|card| card.sample(busy.contains(&card.id), now))
            .collect()
    }

    /// Where `GpuInfo::engines` of card `id` lists the engine `drm::ENGINES[node]`.
    pub(super) fn engine_index(&self, id: u64, node: u32) -> Option<usize> {
        let card = self.cards.iter().find(|card| card.id == id)?;
        card.engines.iter().position(|&at| at == node as usize)
    }
}

struct NvidiaCard {
    id: u64,
    address: String,
    device: PathBuf,
    rest: Rest,
    /// Latest sample already counted, in the driver's own time.
    seen: Option<u64>,
}

/// Use of NVIDIA cards by process, which their driver keeps to its library.
#[derive(Default)]
pub(super) struct NvidiaProcesses {
    cards: Vec<NvidiaCard>,
    round: u32,
}

impl NvidiaProcesses {
    pub fn present(&self) -> bool {
        !self.cards.is_empty()
    }

    pub fn sample(&mut self) -> HashMap<u32, ProcessGpu> {
        if self.round.is_multiple_of(LIST_EVERY) {
            let mut known: HashMap<u64, NvidiaCard> =
                self.cards.drain(..).map(|card| (card.id, card)).collect();
            self.cards = fs::read_dir("/sys/bus/pci/drivers/nvidia")
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    let address = entry.file_name().into_string().ok()?;
                    let id = adapter_id(&address)?;
                    Some(known.remove(&id).unwrap_or(NvidiaCard {
                        id,
                        address,
                        device: entry.path(),
                        rest: Rest::default(),
                        seen: None,
                    }))
                })
                .collect();
        }
        self.round = self.round.wrapping_add(1);
        let now = Instant::now();
        let mut usage = HashMap::new();
        for card in &mut self.cards {
            if suspended(&card.device) || card.rest.resting(now) {
                continue;
            }
            let Some(device) =
                nvml().and_then(|nvml| nvml.device_by_pci_bus_id(card.address.as_str()).ok())
            else {
                continue;
            };
            let idle = add_nvidia(&mut usage, &device, card.id, &mut card.seen);
            card.rest.note(idle, may_sleep(&card.device), now);
        }
        usage
    }
}

/// Returns whether no process did any work on the card.
fn add_nvidia(
    usage: &mut HashMap<u32, ProcessGpu>,
    device: &Device,
    id: u64,
    seen: &mut Option<u64>,
) -> bool {
    // A program using both graphics and compute is in both lists, with the
    // same memory.
    let mut memory: HashMap<u32, Option<u64>> = HashMap::new();
    let graphics = device.running_graphics_processes().unwrap_or_default();
    let compute = device.running_compute_processes().unwrap_or_default();
    for process in graphics.into_iter().chain(compute) {
        let used = match process.used_gpu_memory {
            UsedGpuMemory::Used(bytes) => Some(bytes),
            UsedGpuMemory::Unavailable => None,
        };
        let entry = memory.entry(process.pid).or_default();
        *entry = (*entry).max(used);
    }
    for (pid, used) in memory {
        let entry: &mut ProcessGpu = usage.entry(pid).or_default();
        if let Some(used) = used {
            entry.dedicated = Some(entry.dedicated.unwrap_or(0) + used);
        }
    }
    // The first call only finds where the driver's samples are now.
    let samples = device.process_utilization_stats(*seen).unwrap_or_default();
    let first = seen.is_none();
    *seen = samples
        .iter()
        .map(|sample| sample.timestamp)
        .max()
        .or(*seen);
    if first {
        return false;
    }
    let mut idle = true;
    for sample in samples {
        for (node, used) in [
            (0, sample.sm_util),
            (3, sample.dec_util),
            (4, sample.enc_util),
        ] {
            let util = used as f32;
            if used == 0 || util > 100.0 {
                continue;
            }
            idle = false;
            let entry = usage.entry(sample.pid).or_default();
            // Several samples can cover the time since the last call.
            match entry
                .engines
                .iter_mut()
                .find(|engine| engine.luid == id && engine.node == node)
            {
                Some(engine) => engine.util = engine.util.max(util),
                None => entry.engines.push(ProcessGpuEngine {
                    luid: id,
                    physical: 0,
                    node,
                    name: Arc::from(ENGINES[node as usize]),
                    util,
                }),
            }
        }
    }
    idle
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highest_amd_clock_is_the_last_step() {
        assert_eq!(amd_highest("0: 200Mhz\n1: 2124Mhz *"), Some(2124.0));
        assert_eq!(amd_highest(""), None);
    }

    #[test]
    fn a_card_in_use_does_not_show_its_rest_as_its_clock() {
        assert_eq!(running_clock(Some(900.0), || None, true), Some(900.0));
        assert_eq!(running_clock(Some(0.0), || Some(650.0), true), Some(650.0));
        assert_eq!(running_clock(Some(0.0), || Some(650.0), false), Some(0.0));
        assert_eq!(running_clock(Some(0.0), || None, true), Some(0.0));
        assert_eq!(running_clock(None, || Some(650.0), false), Some(650.0));
        assert_eq!(running_clock(None, || None, true), None);
    }

    #[test]
    fn an_idle_card_that_may_sleep_is_left_alone() {
        let now = Instant::now();
        let mut rest = Rest::default();
        for _ in 0..=Rest::IDLE_READINGS {
            assert!(!rest.resting(now));
            rest.note(true, true, now);
        }
        assert!(rest.resting(now));
        assert!(!rest.resting(now + Rest::PAUSE));
        rest.note(false, true, now);
        assert!(!rest.resting(now));
        // The card showing the desktop never pauses.
        for _ in 0..20 {
            rest.note(true, false, now);
        }
        assert!(!rest.resting(now));
    }
}

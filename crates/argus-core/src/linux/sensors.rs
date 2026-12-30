//! Temperatures and fans from the kernel's `hwmon` drivers.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::hardware::{CoreTemperature, CpuFanReading, CpuSensors, SensorState};

/// Drivers load and unload rarely; their files are looked up again after this
/// many samples.
const LIST_EVERY: u32 = 60;

fn read(path: impl AsRef<Path>) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn celsius(path: &Path) -> Option<f32> {
    let value = read(path)?.parse::<i64>().ok()? as f32 / 1000.0;
    // Thermometers without a reading give zero or a negative number.
    (1.0..=150.0).contains(&value).then_some(value)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Package,
    /// AMD's control temperature, which can lie above the real one.
    Control,
    /// First logical processor of the core.
    Core(u8),
}

#[derive(Default)]
struct Files {
    temperatures: Vec<(Place, PathBuf)>,
    fans: Vec<PathBuf>,
    board: Option<String>,
}

/// Numbers N of the files `<kind>N_input` in a folder.
fn inputs(dir: &Path, kind: &str) -> Vec<u32> {
    let mut numbers: Vec<u32> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let rest = name.to_str()?.strip_prefix(kind)?;
            rest.strip_suffix("_input")?.parse().ok()
        })
        .collect();
    numbers.sort_unstable();
    numbers
}

/// First logical processor by package and the core number `coretemp` uses.
fn core_owners() -> HashMap<(u32, u32), u8> {
    let mut owners = HashMap::new();
    for cpu in 0..=u8::MAX {
        let dir = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        let number = |file: &str| read(format!("{dir}/{file}"))?.parse::<u32>().ok();
        if let (Some(package), Some(core)) = (number("physical_package_id"), number("core_id")) {
            owners.entry((package, core)).or_insert(cpu);
        }
    }
    owners
}

fn place(chip: &str, label: &str, package: u32, owners: &HashMap<(u32, u32), u8>) -> Option<Place> {
    let label = label.to_ascii_lowercase();
    match chip {
        "coretemp" => match label.strip_prefix("core ") {
            Some(core) => owners
                .get(&(package, core.trim().parse().ok()?))
                .map(|&cpu| Place::Core(cpu)),
            None => label.starts_with("package").then_some(Place::Package),
        },
        "k10temp" | "zenpower" => match label.as_str() {
            "tdie" => Some(Place::Package),
            "tctl" => Some(Place::Control),
            // Processors before Ryzen have one thermometer without a name.
            "" => Some(Place::Package),
            _ => None,
        },
        "cpu_thermal" | "soc_thermal" | "cpu-thermal" => Some(Place::Package),
        _ => None,
    }
}

fn find(root: &Path, owners: &HashMap<(u32, u32), u8>) -> Files {
    let mut files = Files::default();
    let mut chips: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    chips.sort();
    for dir in chips {
        let chip = read(dir.join("name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        // /sys/devices/platform/coretemp.1
        let package = fs::canonicalize(dir.join("device"))
            .ok()
            .and_then(|path| path.extension()?.to_str()?.parse().ok())
            .unwrap_or(0);
        for number in inputs(&dir, "temp") {
            let label = read(dir.join(format!("temp{number}_label"))).unwrap_or_default();
            if let Some(place) = place(&chip, &label, package, owners) {
                files
                    .temperatures
                    .push((place, dir.join(format!("temp{number}_input"))));
            }
        }
        // A graphics card's fan is shown with the card.
        if !matches!(
            chip.as_str(),
            "amdgpu" | "radeon" | "nouveau" | "i915" | "xe"
        ) {
            let fans = inputs(&dir, "fan");
            if !fans.is_empty() && files.board.is_none() {
                files.board = Some(chip.clone());
            }
            files.fans.extend(
                fans.into_iter()
                    .map(|number| dir.join(format!("fan{number}_input"))),
            );
        }
    }
    files
}

#[derive(Default)]
pub(super) struct Sensors {
    files: Files,
    /// Fans that turned at least once: a connector without a fan reads zero,
    /// as does a fan that stands still.
    turned: HashSet<usize>,
    round: u32,
}

impl Sensors {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// None when this computer shows no reading at all.
    pub(super) fn sample(&mut self, package_watts: Option<f32>) -> Option<CpuSensors> {
        if self.round.is_multiple_of(LIST_EVERY) {
            self.files = find(Path::new("/sys/class/hwmon"), &core_owners());
        }
        self.round = self.round.wrapping_add(1);
        let mut sensors = read_all(&self.files, &mut self.turned);
        sensors.package_watts = package_watts;
        (sensors.package_celsius.is_some()
            || sensors.control_celsius.is_some()
            || !sensors.core_temperatures.is_empty()
            || !sensors.board_fans.is_empty()
            || package_watts.is_some())
        .then_some(sensors)
    }
}

fn read_all(files: &Files, turned: &mut HashSet<usize>) -> CpuSensors {
    let mut sensors = CpuSensors {
        state: SensorState::Ready,
        ..CpuSensors::default()
    };
    for (place, path) in &files.temperatures {
        let Some(value) = celsius(path) else {
            continue;
        };
        // With several packages, the warmest.
        let warmest = |slot: &mut Option<f32>| *slot = Some(slot.map_or(value, |v| v.max(value)));
        match place {
            Place::Package => warmest(&mut sensors.package_celsius),
            Place::Control => warmest(&mut sensors.control_celsius),
            Place::Core(processor) => sensors.core_temperatures.push(CoreTemperature {
                group: 0,
                processor: *processor,
                celsius: value,
            }),
        }
    }
    for (channel, path) in files.fans.iter().enumerate() {
        let Some(rpm) = read(path).and_then(|rpm| rpm.parse::<u32>().ok()) else {
            continue;
        };
        if rpm > 0 {
            turned.insert(channel);
        }
        if rpm <= 30_000 && turned.contains(&channel) {
            sensors.board_fans.push(CpuFanReading {
                channel: channel.min(usize::from(u8::MAX)) as u8,
                rpm: rpm as f32,
                header: None,
            });
        }
    }
    if !sensors.board_fans.is_empty() {
        sensors.board_sensor.clone_from(&files.board);
    }
    sensors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_laptops_sensors_are_told_apart() {
        let root = std::env::temp_dir().join(format!("argus-hwmon-{}", std::process::id()));
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("hwmon0/name", "acpitz\n");
        write("hwmon0/temp1_input", "27800\n");
        write("hwmon1/name", "coretemp\n");
        write("hwmon1/temp1_label", "Package id 0\n");
        write("hwmon1/temp1_input", "61000\n");
        write("hwmon1/temp2_label", "Core 4\n");
        write("hwmon1/temp2_input", "58000\n");
        write("hwmon2/name", "thinkpad\n");
        write("hwmon2/fan1_input", "2900\n");
        write("hwmon2/fan2_input", "0\n");
        write("hwmon3/name", "amdgpu\n");
        write("hwmon3/fan1_input", "1200\n");
        let files = find(&root, &HashMap::from([((0, 4), 2)]));
        let mut turned = HashSet::new();
        let sensors = read_all(&files, &mut turned);
        assert_eq!(sensors.package_celsius, Some(61.0));
        assert_eq!(sensors.core_temperatures.len(), 1);
        assert_eq!(sensors.core_temperatures[0].processor, 2);
        assert_eq!(sensors.board_fans.len(), 1);
        assert_eq!(sensors.board_sensor.as_deref(), Some("thinkpad"));
        // A fan that stops stays listed.
        write("hwmon2/fan1_input", "0\n");
        assert_eq!(read_all(&files, &mut turned).board_fans[0].rpm, 0.0);
        fs::remove_dir_all(&root).unwrap();
    }
}

//! Names of graphics cards from the databases Linux systems ship.

use std::fs;

const DATABASES: [&str; 3] = [
    "/usr/share/misc/pci.ids",
    "/usr/share/hwdata/pci.ids",
    "/usr/share/pci.ids",
];

/// `Arrow Lake-P [Arc Graphics]` → `Arc Graphics`: the name in brackets is
/// the one on the box, when it is a name and not only a variant.
fn product(name: &str) -> &str {
    let name = name.trim();
    name.rsplit_once('[')
        .and_then(|(_, rest)| rest.strip_suffix(']'))
        .map(str::trim)
        .filter(|inner| inner.len() > 3)
        .unwrap_or(name)
}

/// Finds a device in the text of `pci.ids`.
fn lookup(database: &str, vendor: u16, device: u16) -> Option<&str> {
    let vendor = format!("{vendor:04x}  ");
    let device = format!("{device:04x}  ");
    database
        .lines()
        .skip_while(|line| !line.starts_with(&vendor))
        .skip(1)
        .take_while(|line| line.starts_with('\t') || line.starts_with('#') || line.is_empty())
        .find_map(|line| line.strip_prefix('\t')?.strip_prefix(device.as_str()))
}

/// AMD names a card by device and revision together.
fn lookup_amd(database: &str, device: u16, revision: u16) -> Option<&str> {
    database.lines().find_map(|line| {
        let mut fields = line.splitn(3, ',').map(str::trim);
        let same = u16::from_str_radix(fields.next()?, 16).ok()? == device
            && u16::from_str_radix(fields.next()?, 16).ok()? == revision;
        same.then(|| fields.next()).flatten()
    })
}

/// Maker and model of any device.
pub(super) fn device_name(vendor: u16, device: u16) -> Option<String> {
    let text = DATABASES
        .iter()
        .find_map(|path| fs::read_to_string(path).ok())?;
    let model = lookup(&text, vendor, device)?.trim();
    let prefix = format!("{vendor:04x}  ");
    let maker = text.lines().find_map(|line| line.strip_prefix(&prefix))?;
    // "Realtek Semiconductor Co., Ltd." is long enough without the model.
    let maker = maker.split_ascii_whitespace().next()?.trim_end_matches(',');
    Some(format!("{maker} {model}"))
}

pub(super) fn card_name(vendor: u16, device: u16, revision: u16) -> Option<String> {
    if vendor == 0x1002
        && let Ok(text) = fs::read_to_string("/usr/share/libdrm/amdgpu.ids")
        && let Some(name) = lookup_amd(&text, device, revision)
    {
        return Some(name.to_owned());
    }
    let brand = match vendor {
        0x1002 => "AMD",
        0x10de => "NVIDIA",
        0x8086 => "Intel",
        _ => "",
    };
    let name = DATABASES
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .find_map(|text| lookup(&text, vendor, device).map(|name| product(name).to_owned()))?;
    Some(if brand.is_empty() || name.starts_with(brand) {
        name
    } else {
        format!("{brand} {name}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATABASE: &str = "# comment\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t46a6  Not this one\n8086  Intel Corporation\n\t46a6  Alder Lake-P GT2 [Iris Xe Graphics]\n\t\t1028 0b19  XPS\n\t46a8  Alder Lake-UP3 GT2\n10de  NVIDIA Corporation\n\t28a0  AD107M [GeForce RTX 4060 Max-Q / Mobile]\n";

    #[test]
    fn devices_are_found_under_their_own_vendor() {
        assert_eq!(
            lookup(DATABASE, 0x8086, 0x46a6).map(product),
            Some("Iris Xe Graphics")
        );
        assert_eq!(
            lookup(DATABASE, 0x8086, 0x46a8).map(product),
            Some("Alder Lake-UP3 GT2")
        );
        assert_eq!(lookup(DATABASE, 0x8086, 0x28a0), None);
        assert_eq!(
            lookup(DATABASE, 0x10de, 0x28a0).map(product),
            Some("GeForce RTX 4060 Max-Q / Mobile")
        );
    }

    #[test]
    fn amd_cards_need_the_same_revision() {
        let text = "# List\n15BF,\tC4,\tAMD Radeon 780M Graphics\n15BF,\tC5,\tAMD Radeon 740M\n";
        assert_eq!(
            lookup_amd(text, 0x15bf, 0xc4),
            Some("AMD Radeon 780M Graphics")
        );
        assert_eq!(lookup_amd(text, 0x15bf, 0x01), None);
    }
}

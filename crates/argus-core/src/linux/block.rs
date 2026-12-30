//! Which disk each mounted folder is on, through encryption, LVM and RAID.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// `mountinfo` writes spaces and a few other bytes as octal.
fn unescape(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let octal = (bytes[at] == b'\\')
            .then(|| bytes.get(at + 1..at + 4))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                at += 4;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mounted device's path and the folder, for mounts backed by a device.
fn mounts(mountinfo: &str) -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = Vec::new();
    for line in mountinfo.lines() {
        let Some((mount, source)) = line.split_once(" - ") else {
            continue;
        };
        let mut mount = mount.split(' ').skip(3);
        let (Some(root), Some(folder)) = (mount.next(), mount.next()) else {
            continue;
        };
        let Some(device) = source
            .split(' ')
            .nth(1)
            .filter(|source| source.starts_with("/dev/"))
        else {
            continue;
        };
        // Snap packages and container layers are not folders people store
        // files in, and a bind mount shows part of a disk listed elsewhere.
        if folder.starts_with("/snap/")
            || folder.starts_with("/var/snap/")
            || folder.starts_with("/var/lib/docker/")
            || (root != "/" && all.iter().any(|(known, _)| *known == unescape(device)))
        {
            continue;
        }
        all.push((unescape(device), unescape(folder)));
    }
    all
}

/// Follows a block device down to the disks it is stored on.
fn disks_under(name: &str, class: &Path, depth: u8, out: &mut Vec<String>) {
    if depth == 0 {
        return;
    }
    let dir = class.join(name);
    let below: Vec<_> = fs::read_dir(dir.join("slaves"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    if !below.is_empty() {
        for device in below {
            disks_under(&device, class, depth - 1, out);
        }
        return;
    }
    let disk = if dir.join("partition").exists() {
        // /sys/class/block/sda1 -> …/block/sda/sda1
        fs::canonicalize(&dir)
            .ok()
            .and_then(|path| Some(path.parent()?.file_name()?.to_str()?.to_owned()))
    } else {
        Some(name.to_owned())
    };
    out.extend(disk);
}

/// Folders by disk name (`sda`, `nvme0n1`).
pub(super) fn folders_by_disk() -> HashMap<String, Vec<String>> {
    let class = Path::new("/sys/class/block");
    let mut by_disk: HashMap<String, Vec<String>> = HashMap::new();
    let text = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    for (device, folder) in mounts(&text) {
        // /dev/mapper/name is a link to /dev/dm-0.
        let Some(name) = fs::canonicalize(&device)
            .ok()
            .and_then(|path| path.file_name()?.to_str().map(str::to_owned))
        else {
            continue;
        };
        let mut disks = Vec::new();
        disks_under(&name, class, 8, &mut disks);
        for disk in disks {
            let folders = by_disk.entry(disk).or_default();
            if !folders.contains(&folder) {
                folders.push(folder.clone());
            }
        }
    }
    by_disk
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_keep_real_folders() {
        let text = "\
22 28 0:21 / /proc rw,nosuid - proc proc rw
28 1 253:1 / / rw,relatime shared:1 - ext4 /dev/mapper/ubuntu--vg-root rw
30 28 259:1 / /boot/efi rw - vfat /dev/nvme0n1p1 rw
31 28 7:1 / /snap/core22/1 ro - squashfs /dev/loop1 ro
32 28 253:1 /home/a /mnt/bind rw - ext4 /dev/mapper/ubuntu--vg-root rw
33 28 8:17 / /media/a/My\\040Disk rw - ext4 /dev/sdb1 rw";
        let pair = |device: &str, folder: &str| (device.to_owned(), folder.to_owned());
        assert_eq!(
            mounts(text),
            [
                pair("/dev/mapper/ubuntu--vg-root", "/"),
                pair("/dev/nvme0n1p1", "/boot/efi"),
                pair("/dev/sdb1", "/media/a/My Disk"),
            ]
        );
    }
}

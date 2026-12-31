<div align="center">

<img src="../resources/logo.svg" width="96" height="96" alt="Argus logo">

# Argus for Linux

**An unofficial community version of [Argus](https://github.com/Ray-lea/Argus), the modern task manager**

[Download](https://github.com/mevinuu08/argus-linux/releases) · [Report a problem](https://github.com/mevinuu08/argus-linux/issues) · [The original Argus for Windows](https://github.com/Ray-lea/Argus)

</div>

![Argus on the GNOME desktop: the list of running programs with graphs above it](../packaging/linux/screenshot.png)

This is an early version made by [@mevinuu08](https://github.com/mevinuu08). The Argus project neither makes nor supports it, so please report Linux problems here and not there.

## Install

Get the file for your computer from the [releases page](https://github.com/mevinuu08/argus-linux/releases). Most laptops and PCs need `amd64` or `x86_64`; ARM computers need `arm64` or `aarch64`.

- **Ubuntu, Debian and relatives:** download the `.deb` file, open it, and choose **Install**. Argus then appears among your apps.
- **Other systems:** download the `.AppImage` file, allow it to run (right-click → **Properties** → **Executable as Program**), and open it.

Ubuntu 24.04 or newer, or a system of the same age, is needed. There are no automatic updates: new versions appear on the releases page.

## What works

- Running programs with their processor, memory and disk use, with search, sorting and a tree view
- Ending a program, after asking. For programs that are not yours, the system asks for your password; Argus itself never runs as administrator
- Graphs for the processor, each core, memory, disks, network and graphics cards
- Startup apps, system services, open connections and history

Argus refuses to end the desktop itself, as that would close all your windows.

## What to know

- Where Linux does not tell a number, Argus shows “—” and not a zero. Examples are the network use of each program and the disk use of other users' programs.
- There is no tray icon, taskbar strip, desktop widget, global shortcut or window picker. Closing the window closes Argus.
- Graphs move in small steps to use less of the processor. For smooth movement, choose **Settings → Animations → Chart animations → Smooth**.
- Tested so far: one laptop with an Intel processor and graphics card (Ubuntu 26.04, GNOME), automated X11 and GNOME Wayland sessions, and clean installs on Ubuntu 24.04 and 26.04 for both processor types. AMD and NVIDIA graphics cards and other desktops have not been tested yet, so [reports](https://github.com/mevinuu08/argus-linux/issues) are very welcome.

## Build it yourself

```bash
sudo apt install build-essential pkg-config clang lld patchelf dpkg-dev nodejs libfontconfig1-dev libfreetype-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libx11-xcb-dev libvulkan-dev libdbus-1-dev
packaging/linux/build.sh release argus
packaging/linux/package.sh argus dist
```

[Rust](https://rustup.rs) is needed too. The Linux code is in `crates/argus-core/src/linux` and `packaging/linux`.

## Thanks and license

Argus is by [Ray-lea](https://github.com/Ray-lea) and [its contributors](https://github.com/Ray-lea/Argus/graphs/contributors). The first Linux work this version builds on is by [g0083](https://github.com/g0083/argus-linux). [NullWandererr](https://github.com/NullWandererr/argus-linux) makes another community version, with its own compact interface. Linux versions are discussed in [Argus discussion #611](https://github.com/Ray-lea/Argus/discussions/611).

The source code is in this repository under the [GNU AGPL v3.0 or later](../LICENSE), as is the original.

Built with [Webbinger Team](https://github.com/webbingerteam-design)

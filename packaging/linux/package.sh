#!/usr/bin/env bash
# Makes the .deb and the AppImage of a built Argus.
# Usage: package.sh <binary> <output folder>
# The AppImage needs `appimagetool` and `patchelf` on PATH and its runtime file in
# ARGUS_APPIMAGE_RUNTIME; without them only the .deb is made.
set -euo pipefail
umask 022

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
root=$(cd "$here/../.." && pwd)
binary=$(readlink -f "$1")
mkdir -p "$2"
out=$(cd "$2" && pwd)
id=dev.argus.taskmanager
version=$(sed -n 's/^  "version": "\(.*\)",$/\1/p' "$root/resources/app.json")${ARGUS_LINUX_REVISION:+-linux$ARGUS_LINUX_REVISION}
arch=$(dpkg --print-architecture)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
notices=$work/THIRD-PARTY-NOTICES.txt
node "$root/scripts/notices.mjs" --linux "$notices"

# What both hold, below a prefix.
fill() {
  install -Dm755 "$binary" "$1/bin/argus"
  install -Dm644 "$here/$id.desktop" "$1/share/applications/$id.desktop"
  install -Dm644 "$here/$id.metainfo.xml" "$1/share/metainfo/$id.metainfo.xml"
  install -Dm644 "$root/resources/logo.svg" "$1/share/icons/hicolor/scalable/apps/$id.svg"
  install -Dm644 "$root/LICENSE" "$1/share/doc/argus-linux/copyright"
  install -Dm644 "$notices" "$1/share/doc/argus-linux/THIRD-PARTY-NOTICES.txt"
}

deb=$work/deb
fill "$deb/usr"
# Only an installed package can tell the system what its password prompt says.
install -Dm755 "$here/end-process" "$deb/usr/libexec/argus-linux/end-process"
install -Dm644 "$here/$id.policy" "$deb/usr/share/polkit-1/actions/$id.policy"
mkdir -p "$deb/DEBIAN"
# The libraries the program is linked with, by the packages that hold them.
mkdir -p "$work/debian"
printf 'Source: argus-linux\n\nPackage: argus-linux\nArchitecture: any\n' > "$work/debian/control"
libraries=$(cd "$work" && dpkg-shlibdeps -O "$binary" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
# Opened while running, so the program is not linked with them.
for library in libvulkan1 libwayland-client0 libxkbcommon0 xdg-utils; do
  [[ $libraries =~ (^|[ ,])$library([ ,]|$) ]] || libraries+=", $library"
done
cat > "$deb/DEBIAN/control" <<EOF
Package: argus-linux
Version: $version
Section: utils
Priority: optional
Architecture: $arch
Installed-Size: $(du -sk "$deb/usr" | cut -f1)
Maintainer: mevinuu08 <87071326+mevinuu08@users.noreply.github.com>
Homepage: https://github.com/mevinuu08/argus-linux
Depends: $libraries
Recommends: mesa-vulkan-drivers, pkexec | policykit-1, xdg-desktop-portal, libnotify-bin
Description: task manager (community version of Argus for Linux)
 Shows the running programs with their use of the processor, memory, disk and
 graphics card, and ends those that hang. Also has performance graphs, startup
 apps and services.
 .
 This is an unofficial community version of Argus by Ray-lea and contributors.
EOF
dpkg-deb --build --root-owner-group "$deb" "$out/argus-linux_${version}_$arch.deb"

if [ -n "${ARGUS_APPIMAGE_RUNTIME:-}" ]; then
  app=$work/Argus.AppDir
  fill "$app/usr"
  cp "$app/usr/share/applications/$id.desktop" "$app/usr/share/icons/hicolor/scalable/apps/$id.svg" "$app/"
  ln -s "$id.svg" "$app/.DirIcon"
  # Small libraries a desktop may lack. Never the graphics driver's, the C
  # library or those that must match the running desktop.
  mkdir -p "$app/usr/lib"
  ldd "$binary" | sed -n 's/^\s*\(lib\(xkbcommon-x11\|xcb-xkb\|xkbcommon\)\.so[^ ]*\) => \(\S*\) .*/\3/p' |
    while read -r library; do cp -L "$library" "$app/usr/lib/"; done
  # Found from the program itself: a variable would reach programs it starts.
  patchelf --set-rpath '$ORIGIN/../lib' "$app/usr/bin/argus"
  ln -s usr/bin/argus "$app/AppRun"
  ARCH=$(uname -m) appimagetool --no-appstream --runtime-file "$ARGUS_APPIMAGE_RUNTIME" \
    "$app" "$out/Argus-Linux-${version}-$(uname -m).AppImage"
fi
ls -l "$out"

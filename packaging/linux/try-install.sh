#!/usr/bin/env bash
# Installs the packages on a clean Ubuntu (a throwaway container, as root) and
# starts Argus on a virtual X11 display as an ordinary user.
# Usage: try-install.sh <folder with the packages>
set -euo pipefail
dist=$1
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq "$dist"/argus-linux_*.deb >/dev/null
apt-get install -y -qq xvfb xdotool dbus >/dev/null
useradd -m tester

try() {
  local name=$1
  shift
  runuser -u tester -- env -i HOME=/home/tester PATH=/usr/bin:/bin LANG=C.UTF-8 \
    xvfb-run -a -s "-screen 0 1280x800x24" dbus-run-session -- bash -c '
      "$@" &
      argus=$!
      for _ in $(seq 60); do
        if window=$(xdotool search --onlyvisible --name Argus | head -1) && [ -n "$window" ]; then
          sleep 5
          kill -0 $argus && xdotool getwindowname "$window" && kill $argus && exit 0
        fi
        kill -0 $argus || exit 1
        sleep 1
      done
      exit 1' _ "$@" || {
    echo "$name did not show its window" >&2
    tail -n 40 /home/tester/.local/share/dev.argus.taskmanager/logs/diagnostics/* >&2 || true
    exit 1
  }
  echo "$name shows its window"
}

try "Installed package" argus
# No FUSE in a container: the image unpacks itself instead.
cp "$dist"/Argus-Linux-*.AppImage /tmp/Argus.AppImage
chmod 755 /tmp/Argus.AppImage
apt-get purge -y -qq argus-linux >/dev/null
test ! -e /usr/bin/argus
echo "Package removes cleanly"
try "AppImage" env APPIMAGE_EXTRACT_AND_RUN=1 /tmp/Argus.AppImage

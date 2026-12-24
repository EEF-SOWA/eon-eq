#!/bin/sh
# Installs dist/EON EQ.driver, or removes it with -u. Needs an administrator, and restarts the Mac's audio
# service: sound stops for a second or two in every app.
set -eu
cd "$(dirname "$0")"
PLUGINS=/Library/Audio/Plug-Ins
DEST="$PLUGINS/HAL/EON EQ.driver"
NEW="$PLUGINS/EON EQ.driver.new"
STAMP=$(date +%Y%m%d-%H%M%S)
OLD="$(cd .. && pwd)/dist/EON EQ-$STAMP.driver.old"

if [ "${1:-}" != "-u" ]; then
  codesign --verify --strict "../dist/EON EQ.driver"
  [ ! -e "$NEW" ] || { echo "$NEW is left over from a failed install: move it away first"; exit 1; }
  sudo mkdir -p "$PLUGINS/HAL"
  sudo cp -R "../dist/EON EQ.driver" "$NEW"
  sudo chown -R root:wheel "$NEW"
  codesign --verify --strict "$NEW"
fi
# moved away rather than written over, which would break the loaded copy's signature
[ ! -d "$DEST" ] || { mkdir -p ../dist && sudo mv "$DEST" "$OLD"; }
if [ "${1:-}" != "-u" ]; then
  sudo mv "$NEW" "$DEST" || { [ ! -d "$OLD" ] || sudo mv "$OLD" "$DEST"; exit 1; }
fi
# the driver's name before the app became EON EQ
[ ! -d "$PLUGINS/HAL/CamillaTap.driver" ] || { mkdir -p ../dist && sudo mv "$PLUGINS/HAL/CamillaTap.driver" "../dist/CamillaTap-$STAMP.driver.old"; }
OLD_PID=$(pgrep -x coreaudiod || true)
sudo killall coreaudiod
sleep 2
# one that hangs ignores the polite way; macOS starts a new one by itself
[ "$(pgrep -x coreaudiod || true)" != "$OLD_PID" ] || sudo killall -9 coreaudiod
echo "done"

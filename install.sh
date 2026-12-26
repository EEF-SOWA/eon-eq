#!/bin/sh
# Installs or updates EON EQ in /Applications from the latest GitHub release.
#   --driver     also installs the low latency driver (administrator password, sound stops for a second or two)
#   --uninstall  removes the app and the driver; settings stay in ~/Library/Application Support/eon-eq
set -eu

URL=https://github.com/EEF-SOWA/eon-eq/releases/latest/download/EON-EQ.zip
APP="/Applications/EON EQ.app"

fail() {
  echo "$1" >&2
  exit 1
}

# a function, so a download that breaks off runs nothing
main() {
  case "${1:-}" in
    "" | --driver | --uninstall) ;;
    *) fail "Unknown option $1: use --driver or --uninstall" ;;
  esac
  [ "$(uname -s)" = Darwin ] || fail "EON EQ needs macOS 14.2 or later"
  [ "$(printf '14.2\n%s\n' "$(sw_vers -productVersion)" | sort -V | head -1)" = 14.2 ] ||
    fail "EON EQ needs macOS 14.2 or later"
  [ "$(uname -m)" = arm64 ] || fail "The release is for Apple silicon; on an Intel Mac build it from source"
  ! pgrep -xq eon-eq || fail "EON EQ is running: choose Quit EON EQ in its menu bar menu, then run this again"

  # curl sets no quarantine flag, so Gatekeeper doesn't stop an app without an Apple notarization
  tmp=$(mktemp -d)
  curl -fL --progress-bar -o "$tmp/EON-EQ.zip" "$URL"
  ditto -x -k "$tmp/EON-EQ.zip" "$tmp"
  new="$tmp/EON EQ"

  if [ "${1:-}" = --uninstall ]; then
    [ ! -d "/Library/Audio/Plug-Ins/HAL/EON EQ.driver" ] || sh "$new/install-driver.sh" -u
    [ ! -d "$APP" ] || mv "$APP" "$tmp/removed.app"
    echo "EON EQ is removed"
    return
  fi

  codesign --verify --strict "$new/EON EQ.app"
  [ ! -d "$APP" ] || mv "$APP" "$tmp/old.app"
  mv "$new/EON EQ.app" "$APP" || { [ ! -d "$APP" ] || mv "$APP" "$tmp/partial.app"; [ ! -d "$tmp/old.app" ] || mv "$tmp/old.app" "$APP"; fail "Couldn't install EON EQ"; }
  [ "${1:-}" != --driver ] || sh "$new/install-driver.sh"
  open "$APP"
  echo "EON EQ is installed and open; look for its icon in the menu bar"
}

main "$@"

#!/bin/sh
# Builds dist/EON EQ.app from the release binary (no Apple account needed).
set -eu
cd "$(dirname "$0")"

APP="dist/EON EQ.app"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

# a stable identity keeps the macOS permissions across rebuilds; "-" is an ad-hoc signature
SIGN_ID=${CODESIGN_IDENTITY:-$(git config --get eoneq.codesignIdentity || echo -)}
echo "Signing identity: $SIGN_ID"

# panic messages carry source paths, which would show the builder's home folder
export RUSTFLAGS="--remap-path-prefix=$PWD=/eon-eq --remap-path-prefix=$HOME=/home"
cargo build --release
# nothing is deleted; the binary is renamed into place, as macOS can kill a running app whose file is written over
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/eon-eq "$APP/Contents/MacOS/eon-eq.new"
mv -f "$APP/Contents/MacOS/eon-eq.new" "$APP/Contents/MacOS/eon-eq"
# regenerate with assets/make-icon.sh
cp assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
cp LICENSE assets/fonts/*-OFL.txt "$APP/Contents/Resources/"

# NSAudioCaptureUsageDescription: the process tap; NSMicrophoneUsageDescription: reading the loopback input of
# EON EQ.driver
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>EON EQ</string>
  <key>CFBundleDisplayName</key><string>EON EQ</string>
  <key>CFBundleIdentifier</key><string>dev.local.eoneq</string>
  <key>CFBundleExecutable</key><string>eon-eq</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>14.2</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSUIElement</key><true/>
  <key>NSAudioCaptureUsageDescription</key><string>EON EQ captures system audio via Core Audio Process Tap to apply real-time EQ without a loopback driver.</string>
  <key>NSMicrophoneUsageDescription</key><string>EON EQ reads the sound macOS plays to its virtual output to apply the EQ. It never records a microphone.</string>
</dict>
</plist>
PLIST
codesign --force --sign "$SIGN_ID" "$APP"
codesign --verify --strict "$APP"
codesign -dr - "$APP"
echo "built $APP"

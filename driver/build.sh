#!/bin/sh
# Builds and signs dist/CamillaTap.driver; install.sh puts it in place.
set -eu
cd "$(dirname "$0")"
SIGN_ID="${CODESIGN_IDENTITY:-Camilla Easy Local}"
OUT=../dist/CamillaTap.driver
cargo test --quiet
cargo build --release
mkdir -p "$OUT/Contents/MacOS"
cp target/release/libcamillatap_driver.dylib "$OUT/Contents/MacOS/CamillaTap"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
cat > "$OUT/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>CamillaTap Driver</string>
  <key>CFBundleIdentifier</key><string>dev.local.camillatap.driver</string>
  <key>CFBundleExecutable</key><string>CamillaTap</string>
  <key>CFBundlePackageType</key><string>BNDL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFPlugInFactories</key>
  <dict>
    <key>5C6D9A52-3F0B-4C1E-9B7A-2E8D41F6A7C3</key><string>CamillaTapDriverFactory</string>
  </dict>
  <key>CFPlugInTypes</key>
  <dict>
    <key>443ABAB8-E7B3-491A-B985-BEB9187030DB</key>
    <array><string>5C6D9A52-3F0B-4C1E-9B7A-2E8D41F6A7C3</string></array>
  </dict>
</dict>
</plist>
PLIST
xattr -cr "$OUT"
codesign --force --sign "$SIGN_ID" "$OUT"
codesign --verify --strict "$OUT"
echo "built $OUT"

#!/bin/sh
# Builds and signs dist/EON EQ.driver; install.sh puts it in place.
set -eu
cd "$(dirname "$0")"
SIGN_ID=${CODESIGN_IDENTITY:-$(git config --get eoneq.codesignIdentity || echo -)}
OUT="../dist/EON EQ.driver"
export RUSTFLAGS="--remap-path-prefix=$(cd .. && pwd)=/eon-eq --remap-path-prefix=$HOME=/home"
cargo test --quiet
cargo build --release
mkdir -p "$OUT/Contents/MacOS"
cp target/release/libeon_eq_driver.dylib "$OUT/Contents/MacOS/eon-eq-driver"
# the linker names it by its path in the builder's folder
install_name_tool -id eon-eq-driver "$OUT/Contents/MacOS/eon-eq-driver"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
cat > "$OUT/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>EON EQ Driver</string>
  <key>CFBundleIdentifier</key><string>dev.local.eoneq.driver</string>
  <key>CFBundleExecutable</key><string>eon-eq-driver</string>
  <key>CFBundlePackageType</key><string>BNDL</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFPlugInFactories</key>
  <dict>
    <key>63083B4D-AFB0-44CE-B432-316EC08A2B17</key><string>EonEqDriverFactory</string>
  </dict>
  <key>CFPlugInTypes</key>
  <dict>
    <key>443ABAB8-E7B3-491A-B985-BEB9187030DB</key>
    <array><string>63083B4D-AFB0-44CE-B432-316EC08A2B17</string></array>
  </dict>
</dict>
</plist>
PLIST
xattr -cr "$OUT"
codesign --force --sign "$SIGN_ID" "$OUT"
codesign --verify --strict "$OUT"
echo "built $OUT"

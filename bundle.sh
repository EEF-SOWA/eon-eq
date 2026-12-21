#!/bin/sh
# Builds dist/CamillaDSP2.app from the release binary (no Apple account needed).
set -eu
cd "$(dirname "$0")"

APP="dist/CamillaDSP2.app"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

SIGN_ID=${CODESIGN_IDENTITY:-}
if [ -z "$SIGN_ID" ]; then
  IDENTITIES=$(security find-identity -v -p codesigning)
  MATCH_COUNT=$(printf '%s\n' "$IDENTITIES" | awk '
    /^[[:space:]]*[0-9]+\)[[:space:]]+[[:xdigit:]]+[[:space:]]+"Camilla Easy Local"[[:space:]]*$/ && !seen[toupper($2)]++ { count++ }
    END { print count+0 }
  ')
  case "$MATCH_COUNT" in
    0) SIGN_ID=- ;;
    1) SIGN_ID="Camilla Easy Local" ;;
    *) echo 'Multiple "Camilla Easy Local" signing identities found. Set CODESIGN_IDENTITY to a specific SHA-1 hash.' >&2
       exit 1 ;;
  esac
fi
echo "Signing identity: $SIGN_ID"
if [ "$SIGN_ID" = - ]; then
  echo 'Warning: ad-hoc signing changes the signature hash when the binary changes and can reset macOS Microphone TCC permission. Set CODESIGN_IDENTITY or create a "Camilla Easy Local" code-signing certificate in Keychain Access.' >&2
fi

cargo build --release
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp target/release/camilladsp2 "$APP/Contents/MacOS/camilladsp2"
# regenerate with assets/make-icon.sh
cp assets/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"

# NSMicrophoneUsageDescription: the spawned camilladsp captures BlackHole under this app's TCC identity
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>CamillaDSP2</string>
  <key>CFBundleDisplayName</key><string>CamillaDSP2</string>
  <key>CFBundleIdentifier</key><string>dev.local.camilladsp2</string>
  <key>CFBundleExecutable</key><string>camilladsp2</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSUIElement</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>CamillaDSP records the loopback device (BlackHole) to process system audio.</string>
</dict>
</plist>
PLIST
codesign --force --sign "$SIGN_ID" "$APP"
echo "built $APP"

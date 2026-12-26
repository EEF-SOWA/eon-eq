#!/bin/sh
# Builds, signs and packs dist/EON-EQ.zip, the file install.sh downloads. To publish it:
#   gh release create "v$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)" dist/EON-EQ.zip --generate-notes
set -eu
cd "$(dirname "$0")"
cargo test --quiet
./bundle.sh
./driver/build.sh
for f in "dist/EON EQ.app/Contents/MacOS/eon-eq" "dist/EON EQ.driver/Contents/MacOS/eon-eq-driver"; do
  if LC_ALL=C grep -aqF "$HOME" "$f"; then
    echo "$f contains the path of your home folder" >&2
    exit 1
  fi
done
STAGE=$(mktemp -d)
mkdir "$STAGE/EON EQ"
ditto "dist/EON EQ.app" "$STAGE/EON EQ/EON EQ.app"
ditto "dist/EON EQ.driver" "$STAGE/EON EQ/EON EQ.driver"
cp driver/install.sh "$STAGE/EON EQ/install-driver.sh"
ditto -c -k --norsrc --keepParent "$STAGE/EON EQ" dist/EON-EQ.zip
echo "built dist/EON-EQ.zip"

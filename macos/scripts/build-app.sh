#!/usr/bin/env bash
# Build Agent of Empires.app with bundle id com.agentofempires.mac.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
configuration="${1:-release}"

swift build --package-path "$here" -c "$configuration" --product AoEMac
bin_dir="$(swift build --package-path "$here" -c "$configuration" --show-bin-path)"

app="$here/build/Agent of Empires.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/bin"
cp "$here/Supporting/Info.plist" "$app/Contents/Info.plist"
cp "$bin_dir/AoEMac" "$app/Contents/MacOS/AoEMac"

if [[ -n "${AOE_BINARY:-}" ]]; then
  cp "$AOE_BINARY" "$app/Contents/Resources/bin/aoe"
  chmod +x "$app/Contents/Resources/bin/aoe"
fi

identity="${CODESIGN_IDENTITY:--}"
sign_nested() {
  if [[ "$identity" == "-" ]]; then
    codesign --force --sign - "$1"
  else
    codesign --force --options runtime --sign "$identity" "$1"
  fi
}

if [[ -f "$app/Contents/Resources/bin/aoe" ]]; then
  sign_nested "$app/Contents/Resources/bin/aoe"
fi
sign_nested "$app"

echo "$app"

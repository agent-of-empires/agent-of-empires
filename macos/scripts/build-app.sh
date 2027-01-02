#!/usr/bin/env bash
# Build Agent of Empires.app with bundle id com.agentofempires.mac.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
configuration="${1:-release}"

swift build --package-path "$here" -c "$configuration" --product AoEMac
bin_dir="$(swift build --package-path "$here" -c "$configuration" --show-bin-path)"

app="$here/build/Agent of Empires.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$here/Supporting/Info.plist" "$app/Contents/Info.plist"
cp "$here/Supporting/AppIcons/AppIcon.icns" "$app/Contents/Resources/AppIcon.icns"
cp "$here/Supporting/AppIcons/AppIcon-dark.icns" "$app/Contents/Resources/AppIcon-dark.icns"
cp "$bin_dir/AoEMac" "$app/Contents/MacOS/AoEMac"

if [[ -n "${AOE_BINARY:-}" ]]; then
  cp "$AOE_BINARY" "$app/Contents/MacOS/aoe"
  chmod +x "$app/Contents/MacOS/aoe"
fi

identity="${CODESIGN_IDENTITY:--}"
sign_nested() {
  if [[ "$identity" == "-" ]]; then
    codesign --force --sign - "$1"
  else
    codesign --force --options runtime --timestamp --sign "$identity" "$1"
  fi
}

if [[ -f "$app/Contents/MacOS/aoe" ]]; then
  sign_nested "$app/Contents/MacOS/aoe"
fi
sign_nested "$app"

echo "$app"

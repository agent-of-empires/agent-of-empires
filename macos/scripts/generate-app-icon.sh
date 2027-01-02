#!/usr/bin/env bash
# Regenerate the Mac app icons from the SVG sources in Supporting/AppIcons.
# Needs rsvg-convert (brew install librsvg); iconutil ships with macOS.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
icons="$here/Supporting/AppIcons"

if ! command -v rsvg-convert >/dev/null 2>&1; then
  echo "rsvg-convert is required to regenerate the app icons (brew install librsvg)." >&2
  exit 1
fi

render() {
  local source="$1" output="$2"
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN
  local iconset="$tmp/AppIcon.iconset"
  mkdir -p "$iconset"
  for size in 16 32 128 256 512; do
    rsvg-convert -w "$size" -h "$size" "$source" -o "$iconset/icon_${size}x${size}.png"
    rsvg-convert -w "$((size * 2))" -h "$((size * 2))" "$source" -o "$iconset/icon_${size}x${size}@2x.png"
  done
  iconutil -c icns "$iconset" -o "$output"
}

render "$icons/AppIcon-light.svg" "$icons/AppIcon.icns"
render "$icons/AppIcon-dark.svg" "$icons/AppIcon-dark.icns"
echo "Wrote $icons/AppIcon.icns and $icons/AppIcon-dark.icns"

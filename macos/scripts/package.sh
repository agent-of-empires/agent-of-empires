#!/usr/bin/env bash
# Sign and notarize Agent of Empires.app, then staple the ticket.
# Needs AOE_BINARY, MACOS_SIGN_IDENTITY and MACOS_NOTARY_PROFILE (an xcrun notarytool keychain profile).
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
: "${AOE_BINARY:?set AOE_BINARY to the release aoe binary to bundle}"
: "${MACOS_SIGN_IDENTITY:?set MACOS_SIGN_IDENTITY to a Developer ID Application identity}"
: "${MACOS_NOTARY_PROFILE:?set MACOS_NOTARY_PROFILE to a notarytool keychain profile}"

AOE_BINARY="$AOE_BINARY" CODESIGN_IDENTITY="$MACOS_SIGN_IDENTITY" "$here/scripts/build-app.sh" release
app="$here/build/Agent of Empires.app"
if [[ ! -x "$app/Contents/MacOS/aoe" ]]; then
  echo "The built app has no bundled aoe binary at Contents/MacOS/aoe." >&2
  exit 1
fi
codesign --verify --strict --verbose=2 "$app/Contents/MacOS/aoe"
archive="$here/build/Agent-of-Empires-mac.zip"
rm -f "$archive"
ditto -c -k --keepParent "$app" "$archive"
xcrun notarytool submit "$archive" --keychain-profile "$MACOS_NOTARY_PROFILE" --wait
xcrun stapler staple "$app"
rm -f "$archive"
ditto -c -k --keepParent "$app" "$archive"
verify_dir="$(mktemp -d)"
trap 'rm -rf "$verify_dir"' EXIT
ditto -x -k "$archive" "$verify_dir"
spctl --assess --type execute --verbose "$verify_dir/Agent of Empires.app"

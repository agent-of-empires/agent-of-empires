#!/usr/bin/env bash
# Sign and notarize Agent of Empires.app, then staple the ticket.
# Needs MACOS_SIGN_IDENTITY and MACOS_NOTARY_PROFILE (an xcrun notarytool keychain profile).
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
: "${MACOS_SIGN_IDENTITY:?set MACOS_SIGN_IDENTITY to a Developer ID Application identity}"
: "${MACOS_NOTARY_PROFILE:?set MACOS_NOTARY_PROFILE to a notarytool keychain profile}"

CODESIGN_IDENTITY="$MACOS_SIGN_IDENTITY" "$here/scripts/build-app.sh" release
app="$here/build/Agent of Empires.app"
archive="$here/build/Agent-of-Empires-mac.zip"
rm -f "$archive"
ditto -c -k --keepParent "$app" "$archive"
xcrun notarytool submit "$archive" --keychain-profile "$MACOS_NOTARY_PROFILE" --wait
xcrun stapler staple "$app"
spctl --assess --type execute --verbose "$app"

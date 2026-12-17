#!/usr/bin/env bash
# Notarize + staple a Developer-ID-signed DMG, then prove Gatekeeper accepts it.
# Usage: notarize-dmg.sh <dmg>. Needs APPLE_ID, APPLE_APP_SPECIFIC_PASSWORD, APPLE_TEAM_ID.
# Submit is single-shot (a duplicate submission is harmless but wastes Apple's
# queue); wait + staple retry because Apple's ticket CDN lags the verdict.
set -euo pipefail

DMG="${1:?usage: notarize-dmg.sh <dmg>}"
[[ "$(uname -s)" == "Darwin" ]] || { echo "macOS required" >&2; exit 1; }
[[ -f "$DMG" ]] || { echo "DMG not found: $DMG" >&2; exit 1; }
: "${APPLE_ID:?APPLE_ID is required}"
: "${APPLE_APP_SPECIFIC_PASSWORD:?APPLE_APP_SPECIFIC_PASSWORD is required}"
: "${APPLE_TEAM_ID:?APPLE_TEAM_ID is required}"

retry() {
  local attempt=1 delay=5
  until "$@"; do
    local status=$?
    (( attempt >= 5 )) && { echo "failed after $attempt attempts: $*" >&2; return "$status"; }
    echo "attempt $attempt failed; retrying in ${delay}s: $*" >&2
    sleep "$delay"; attempt=$((attempt + 1)); delay=$((delay * 2))
  done
}

auth=(--apple-id "$APPLE_ID" --password "$APPLE_APP_SPECIFIC_PASSWORD" --team-id "$APPLE_TEAM_ID")

response="$(xcrun notarytool submit "$DMG" "${auth[@]}" --output-format json)"
id="$(jq -er '.id' <<<"$response")" || { echo "no submission id: $response" >&2; exit 1; }
retry xcrun notarytool wait "$id" "${auth[@]}" --timeout 30m

status="$(xcrun notarytool info "$id" "${auth[@]}" --output-format json | jq -r '.status')"
if [[ "$status" != "Accepted" ]]; then
  xcrun notarytool log "$id" "${auth[@]}" || true
  echo "notarization status: $status" >&2
  exit 1
fi

retry xcrun stapler staple "$DMG"
xcrun stapler validate "$DMG"
spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"

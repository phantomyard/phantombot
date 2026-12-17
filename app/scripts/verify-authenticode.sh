#!/usr/bin/env bash
# Fail-closed Authenticode check for a signed Windows installer.
#
#   verify-authenticode.sh <file.exe> <expected signer CN> [trust-roots.pem]
#
# Passes only when osslsigncode fully verifies the signature (digest,
# PKCS#7 signature, certificate chain to the given roots, timestamp) AND the
# leaf signer's subject CN is exactly the expected one. Any osslsigncode
# failure fails this script: a corrupt signature that still carries the right
# CN must never be released. Default roots = the system CA bundle, which
# holds SSL.com's public roots (signing cert and timestamp authority).
set -euo pipefail

file=${1:?usage: verify-authenticode.sh <file> <expected-cn> [cafile]}
expected=${2:?expected signer CN required}
cafile=${3:-/etc/ssl/certs/ca-certificates.crt}

[ -s "$file" ] || { echo "::error::${file} missing or empty"; exit 1; }

set +e
out=$(osslsigncode verify -in "$file" -CAfile "$cafile" -TSA-CAfile "$cafile" 2>&1)
rc=$?
set -e
echo "$out"

if [ "$rc" -ne 0 ]; then
  echo "::error::${file}: Authenticode verification FAILED (osslsigncode exit ${rc})"
  exit 1
fi
case "$out" in
  *"No signature found"*) echo "::error::${file} is NOT signed"; exit 1 ;;
esac
grep -q '^Signature verification: ok' <<<"$out" \
  || { echo "::error::${file}: no 'Signature verification: ok'"; exit 1; }

# Leaf signer subject only (first Subject under "Signer's certificate"),
# matched on an exact CN so "CN=<expected> Evil" does not pass.
subject=$(awk '/Signer.s certificate:/{s=1} s && /Subject:/{sub(/^[[:space:]]*Subject:[[:space:]]*/,""); print; exit}' <<<"$out")
esc=$(printf '%s' "$expected" | sed 's/[][\.*^$/]/\\&/g')
grep -Eq "(^|[/,][[:space:]]*)CN[[:space:]]*=[[:space:]]*${esc}([/,]|$)" <<<"$subject" \
  || { echo "::error::${file}: signer subject '${subject}' is not CN=${expected}"; exit 1; }

echo "OK: ${file} signed and verified as CN=${expected}"

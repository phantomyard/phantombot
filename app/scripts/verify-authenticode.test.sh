#!/usr/bin/env bash
# Regression test for verify-authenticode.sh with REAL Authenticode
# signatures: a throwaway CA signs a minimal PE, then we prove the guard
# accepts the good file and rejects unsigned, corrupt-signature,
# tampered-body, wrong-signer, lookalike-CN and untrusted-root files.
# Needs: osslsigncode, openssl, python3.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
verify="$here/verify-authenticode.sh"
cn="Andrew Hodges"
w=${KEEP_DIR:-$(mktemp -d)}   # KEEP_DIR=<dir> keeps fixtures for debugging
[ -n "${KEEP_DIR:-}" ] || trap 'rm -rf "$w"' EXIT
cd "$w"

ca() { # name subject
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "$2" \
    -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign \
    -keyout "$1.key" -out "$1.pem" 2>/dev/null
}
leaf() { # name subject ca
  openssl req -newkey rsa:2048 -nodes -subj "$2" -keyout "$1.key" -out "$1.csr" 2>/dev/null
  printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=codeSigning\n' > ext.cnf
  openssl x509 -req -in "$1.csr" -CA "$3.pem" -CAkey "$3.key" -CAcreateserial -days 1 \
    -extfile ext.cnf -out "$1.pem" 2>/dev/null
}
sign() { # leaf in out
  osslsigncode sign -certs "$1.pem" -key "$1.key" -h sha256 -in "$2" -out "$3" >/dev/null
}

ca root "/CN=Test Root"
ca other "/CN=Untrusted Root"
leaf good "/O=Test/CN=${cn}" root
leaf wrong "/CN=Mallory" root
leaf look "/CN=${cn} Evil" root
leaf stray "/CN=${cn}" other

python3 "$here/make-test-pe.py" plain.exe
sign good plain.exe good.exe
sign wrong plain.exe wrong.exe
sign look plain.exe look.exe
sign stray plain.exe stray.exe

# Corrupt one byte of the signer's RSA signature (the last 256 bytes of the
# PKCS#7 blob hold it), leaving the PE digest and the certificate untouched.
python3 - <<'PY'
import struct
d = bytearray(open("good.exe", "rb").read())
pe = struct.unpack_from("<I", d, 0x3C)[0]
sec = pe + 24 + 112 + 4 * 8          # PE32+ data directory #4 (security)
off, size = struct.unpack_from("<II", d, sec)
blob = d[off + 8: off + size]
end = len(blob.rstrip(b"\0"))
d[off + 8 + end - 10] ^= 0xFF
open("badsig.exe", "wb").write(d)
# Tamper the code section after signing (PE digest mismatch).
d = bytearray(open("good.exe", "rb").read())
d[0x200] ^= 0xFF
open("tampered.exe", "wb").write(d)
PY

fail=0
expect() { # want file
  if "$verify" "$2" "$cn" root.pem >"$2.log" 2>&1; then got=pass; else got=fail; fi
  if [ "$got" = "$1" ]; then echo "ok   $1 $2"; else echo "FAIL want $1 got $got: $2"; cat "$2.log"; fail=1; fi
}
expect pass good.exe
expect fail plain.exe
expect fail badsig.exe
expect fail tampered.exe
expect fail wrong.exe
expect fail look.exe
expect fail stray.exe
exit $fail

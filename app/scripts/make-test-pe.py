#!/usr/bin/env python3
"""Write a minimal, valid PE32+ (x64) executable to argv[1].

Test fixture only: it gives verify-authenticode.test.sh a real PE that
osslsigncode can sign, so the release signature guard is exercised against
genuine Authenticode signatures rather than mocked output.
"""
import struct
import sys

dos = bytearray(64)
dos[0:2] = b"MZ"
struct.pack_into("<I", dos, 0x3C, 0x40)

coff = struct.pack("<HHIIIHH", 0x8664, 1, 0, 0, 0, 0xF0, 0x22)
opt = struct.pack(
    "<HBBIIIIIQIIHHHHHHIIIIHHQQQQII",
    0x20B, 14, 0, 0x200, 0, 0, 0x1000, 0x1000,
    0x140000000, 0x1000, 0x200,
    6, 0, 0, 0, 6, 0, 0,
    0x2000, 0x200, 0, 3, 0x8160,
    0x100000, 0x1000, 0x100000, 0x1000, 0, 16,
) + bytes(16 * 8)
sect = struct.pack("<8sIIIIIIHHI", b".text", 0x10, 0x1000, 0x200, 0x200, 0, 0, 0, 0, 0x60000020)

hdr = bytes(dos) + b"PE\0\0" + coff + opt + sect
assert len(opt) == 0xF0, len(opt)
body = b"\xC3" + bytes(0x1FF)
with open(sys.argv[1], "wb") as f:
    f.write(hdr.ljust(0x200, b"\0") + body)

#!/usr/bin/env python3
"""Rebuild a file from an Apple BXDIFF50 "patch" whose source is empty.

Recent full installers (Tahoe 26.7+) carry BaseSystem only as
AssetData/payloadv2/basesystem_patches/x86_64BaseSystem.dmg in the update zip: a BXDIFF50 file
against an empty source, i.e. the whole image, pbzx-compressed. Layout (little-endian):

    0x00  "BXDIFF50"
    0x08  u64  (0)
    0x10  u64  size of the result
    0x18  u64  size of the source: 0 here (a real patch otherwise, which this can't apply)
    0x20  u64  size of this file
    0x28  20 bytes  SHA-1 of the result
    0x3c  pbzx stream: the result

    bxdiff.py PATCH OUTPUT [CHUNKLIST]   # CHUNKLIST: Apple's .chunklist of the result, checked too
"""
import hashlib
import struct
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import pbzx  # noqa: E402


class Hashing:
    """A writer that hashes what goes through it."""

    def __init__(self, f):
        self.f, self.sha1 = f, hashlib.sha1()

    def write(self, b):
        self.sha1.update(b)
        return self.f.write(b)


def check_chunklist(path: Path, chunklist: Path) -> None:
    d = chunklist.read_bytes()
    magic, _hs, _ver, _meth, _sig, _pad, n, off, _sigoff = struct.unpack("<4sIBBBBQQQ", d[:36])
    if magic != b"CNKL":
        raise ValueError(f"{chunklist} is not a chunklist")
    with path.open("rb") as f:
        for i in range(n):
            size, digest = struct.unpack("<I32s", d[off + i * 36: off + i * 36 + 36])
            if hashlib.sha256(f.read(size)).digest() != digest:
                raise ValueError(f"chunk {i} does not match {chunklist.name}")
        if f.read(1):
            raise ValueError(f"longer than {chunklist.name} says")


def main(argv: list[str]) -> int:
    if len(argv) not in (3, 4):
        sys.exit(__doc__)
    patch, out = Path(argv[1]), Path(argv[2])
    with patch.open("rb") as f:
        head = f.read(0x3C)
        if head[:8] != b"BXDIFF50":
            sys.exit(f"bxdiff.py: {patch} is not a BXDIFF50 file")
        size, src_size = struct.unpack("<QQ", head[0x10:0x20])
        if src_size:
            sys.exit(f"bxdiff.py: {patch} patches a {src_size}-byte source; only empty-source patches are supported")
        want = head[0x28:0x3C]
        with out.open("wb") as o:
            h = Hashing(o)
            n = pbzx.decode(f, h)
    if n != size or h.sha1.digest() != want:
        out.unlink()
        sys.exit(f"bxdiff.py: result does not match the header ({n} of {size} bytes, SHA-1 {h.sha1.hexdigest()})")
    if len(argv) == 4:
        check_chunklist(out, Path(argv[3]))
    print(f"{out}: {size} bytes, SHA-1 {want.hex()}" + (" and chunklist" if len(argv) == 4 else "") + " ok")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv))
    except ValueError as e:
        sys.exit(f"bxdiff.py: {e}")

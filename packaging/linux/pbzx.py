#!/usr/bin/env python3
"""Decode an Apple pbzx stream from stdin to stdout.

pbzx: the magic "pbzx", an 8-byte big-endian chunk size, then chunks of
(8-byte uncompressed size, 8-byte length, data) until the end of the stream. Data starting
with the xz magic is an xz stream; otherwise it is stored as is.

Used for a macOS .pkg's Payload (the output is a cpio archive) and for the body of the
BXDIFF50 "patches" in a full installer's update zip (see bxdiff.py).
"""
import lzma
import struct
import sys


def decode(i, o) -> int:
    if i.read(4) != b"pbzx":
        raise ValueError("not a pbzx stream")
    i.read(8)  # nominal chunk size (16 MiB in packages, 1 MiB in BaseSystem patches)
    total = 0
    while True:
        head = i.read(16)
        if not head:
            return total
        if len(head) < 16:
            raise ValueError("truncated chunk header")
        _size, length = struct.unpack(">QQ", head)
        data = i.read(length)
        if len(data) < length:
            raise ValueError("truncated chunk")
        out = lzma.decompress(data) if data[:6] == b"\xfd7zXZ\x00" else data
        o.write(out)
        total += len(out)


if __name__ == "__main__":
    try:
        decode(sys.stdin.buffer, sys.stdout.buffer)
    except BrokenPipeError:
        sys.exit(0)
    except ValueError as e:
        sys.exit(f"pbzx.py: {e}")

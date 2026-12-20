#!/usr/bin/env python3
"""Decode an Apple pbzx stream (the Payload of a macOS .pkg) from stdin to stdout.

pbzx: the magic "pbzx", an 8-byte big-endian chunk size, then chunks of
(8-byte flags, 8-byte length, data). Data starting with the xz magic is an xz stream;
otherwise it is stored as is. The output is a cpio archive.
"""
import lzma
import struct
import sys


def main() -> int:
    i, o = sys.stdin.buffer, sys.stdout.buffer
    if i.read(4) != b"pbzx":
        sys.exit("pbzx.py: not a pbzx stream")
    flags = struct.unpack(">Q", i.read(8))[0]
    while flags & (1 << 24):
        head = i.read(16)
        if len(head) < 16:
            sys.exit("pbzx.py: truncated stream")
        flags, length = struct.unpack(">QQ", head)
        data = i.read(length)
        if len(data) < length:
            sys.exit("pbzx.py: truncated chunk")
        o.write(lzma.decompress(data) if data[:6] == b"\xfd7zXZ\x00" else data)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except BrokenPipeError:
        sys.exit(0)

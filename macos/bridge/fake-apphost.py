#!/usr/bin/env python3
"""CI: a stand-in for wsm's app host (crates/wsm-coherence/src/appwire.rs) for `wsmbridge apps`.
Serves one window (id 7, 320x240) and a frame for each NEXT: lossless deltas when the bridge takes
them (the whole window, then a changing square), else JPEG_FILE; logs what the bridge sends back. Usage: fake-apphost.py JPEG_FILE LOG_FILE (prints the port)."""
import socket, struct, sys

jpeg = open(sys.argv[1], "rb").read()
log = open(sys.argv[2], "w", buffering=1)
srv = socket.socket()
srv.bind(("127.0.0.1", 0))
srv.listen(1)
print(srv.getsockname()[1], flush=True)
NAMES = {64: "hello", 65: "next", 66: "pointer", 67: "button", 68: "scroll", 69: "key", 70: "resize", 71: "close", 72: "focus", 73: "release"}


def send(c, kind, body):
    c.sendall(struct.pack("<IB", len(body) + 1, kind) + body)


def s(x):
    b = x.encode()
    return struct.pack("<I", len(b)) + b


def lz4_literals(b):
    """A raw LZ4 block that is all literals (valid LZ4; what a real encoder makes of noise)."""
    n = len(b)
    if n < 15:
        return bytes([n << 4]) + b
    out = bytearray([0xF0])
    n -= 15
    while n >= 255:
        out.append(255)
        n -= 255
    out.append(n)
    return bytes(out) + b


def delta(rects):
    """FMT_DELTA: count, then x, y, w, h, length, LZ4 of the BGRX rows, for each rectangle."""
    out = struct.pack("<I", len(rects))
    for x, y, w, h, shade in rects:
        z = lz4_literals(bytes([shade, 128, 255 - shade, 0]) * (w * h))
        out += struct.pack("<IIIII", x, y, w, h, len(z)) + z
    return out


def recvn(c, n):
    b = b""
    while len(b) < n:
        d = c.recv(n - len(b))
        if not d:
            raise EOFError
        b += d
    return b


c, _ = srv.accept()
try:
    while True:
        (n,) = struct.unpack("<I", recvn(c, 4))
        b = recvn(c, n)
        kind, rest = b[0], b[1:]
        if kind == 64:
            (tl,) = struct.unpack("<I", rest[:4])
            token = rest[4:4 + tl].decode()
            formats = rest[4 + tl]
            log.write(f"hello token={token} formats={formats}\n")
            frames = 0
            if token != "tok":
                break
            send(c, 1, struct.pack("<III", 7, 320, 240) + s("CI contained") + s("ci"))
        elif kind == 65:
            if formats & 4:
                rects = [(0, 0, 320, 240, 40)] if frames == 0 else [(64 * (frames % 4), 64, 64, 64, 40 * frames % 256)]
                send(c, 2, struct.pack("<IIIB", 7, 320, 240, 4) + delta(rects))
                log.write("delta frame\n")
            else:
                send(c, 2, struct.pack("<IIIB", 7, 320, 240, 1) + jpeg)
            frames += 1
        elif kind == 69:
            wid, code, down = struct.unpack("<IIB", rest[:9])
            log.write(f"key {wid} {code} {down}\n")
        else:
            log.write(f"{NAMES.get(kind, kind)} {rest[:4].hex()}\n")
except EOFError:
    pass

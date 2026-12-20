#!/usr/bin/env python3
"""CI: a stand-in for wsm's app host (crates/wsm-coherence/src/appwire.rs) for `wsmbridge apps`.
Serves one window (id 7, 320x240) and a frame of JPEG_FILE for each NEXT; logs what the bridge
sends back. Usage: fake-apphost.py JPEG_FILE LOG_FILE (prints the port)."""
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
            log.write(f"hello token={token} formats={rest[4 + tl]}\n")
            if token != "tok":
                break
            send(c, 1, struct.pack("<III", 7, 320, 240) + s("CI contained") + s("ci"))
        elif kind == 65:
            send(c, 2, struct.pack("<IIIB", 7, 320, 240, 1) + jpeg)
        elif kind == 69:
            wid, code, down = struct.unpack("<IIB", rest[:9])
            log.write(f"key {wid} {code} {down}\n")
        else:
            log.write(f"{NAMES.get(kind, kind)} {rest[:4].hex()}\n")
except EOFError:
    pass

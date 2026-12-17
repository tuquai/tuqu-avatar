"""Framing between LiveTalking and the Ditto worker (avatars/ditto/worker.py) over its stdin/stdout.

Shared by both sides, numpy and struct only (the worker runs in Ditto's own venv).
  ready  (worker → client, once):  b"DTRY" + int32 frame size (512) + int32 n
                                   + float32 M_c2o[n, 2, 3]: where each avatar frame has its face
                                   (the client places an in-between frame's mouth between two)
  step   (client → worker):        b"DTST" + int32 n_samples + int32 first + int32 n_idx
                                   + float32 pcm[n_samples] + int32 idxs[n_idx]
         Feed n_samples of 16 kHz audio (the stream's next samples), then render the stream's
         frames first .. first + n_idx - 1 on source frames idxs; first < 0 renders nothing for
         the frames before 0.
  reply  (worker → client):        b"DTRE" + int32 n, then n times: uint8 ok
                                   [+ float32 M_c2o[2, 3] + uint8 rgb[size, size, 3] if ok]
"""
import struct

import numpy as np

READY, STEP, REPLY = b"DTRY", b"DTST", b"DTRE"


def read_exact(f, n):
    buf = bytearray()
    while len(buf) < n:
        part = f.read(n - len(buf))
        if not part:
            raise EOFError(f"ditto worker pipe closed after {len(buf)} of {n} bytes")
        buf += part
    return bytes(buf)


def expect(f, magic):
    got = read_exact(f, 4)
    if got != magic:
        raise ValueError(f"ditto protocol: expected {magic!r}, got {got!r}")


def write_ready(f, size, places):
    places = np.ascontiguousarray(places, np.float32).reshape(-1, 2, 3)
    f.write(READY + struct.pack("<ii", size, len(places)) + places.tobytes())
    f.flush()


def read_ready(f):
    """(frame size, M_c2o [n, 2, 3] of each avatar frame)."""
    expect(f, READY)
    size, n = struct.unpack("<ii", read_exact(f, 8))
    return size, np.frombuffer(read_exact(f, 24 * n), np.float32).reshape(n, 2, 3)


def write_step(f, pcm, first, idxs):
    pcm = np.ascontiguousarray(pcm, np.float32)
    idxs = np.ascontiguousarray(idxs, np.int32)
    f.write(STEP + struct.pack("<iii", len(pcm), first, len(idxs)) + pcm.tobytes() + idxs.tobytes())
    f.flush()


def read_step(f):
    """(pcm, first, idxs), or None at a clean end of input."""
    magic = f.read(4)
    if not magic:
        return None
    if magic != STEP:
        raise ValueError(f"ditto protocol: expected {STEP!r}, got {magic!r}")
    n, first, k = struct.unpack("<iii", read_exact(f, 12))
    pcm = np.frombuffer(read_exact(f, 4 * n), np.float32)
    idxs = np.frombuffer(read_exact(f, 4 * k), np.int32)
    return pcm, first, idxs


def write_reply(f, frames, size):
    """frames: list of None or (M_c2o 2x3, rgb uint8 size x size x 3)."""
    parts = [REPLY, struct.pack("<i", len(frames))]
    for fr in frames:
        if fr is None:
            parts.append(b"\x00")
            continue
        m, rgb = fr
        if rgb.shape != (size, size, 3) or rgb.dtype != np.uint8:
            raise ValueError(f"ditto reply frame must be uint8 {size}x{size}x3, got {rgb.dtype} {rgb.shape}")
        parts += [b"\x01", np.ascontiguousarray(m[:2, :3], np.float32).tobytes(), rgb.tobytes()]
    f.write(b"".join(parts))
    f.flush()


def read_reply(f, size):
    expect(f, REPLY)
    n = struct.unpack("<i", read_exact(f, 4))[0]
    out = []
    for _ in range(n):
        if read_exact(f, 1) == b"\x00":
            out.append(None)
            continue
        m = np.frombuffer(read_exact(f, 24), np.float32).reshape(2, 3)
        rgb = np.frombuffer(read_exact(f, size * size * 3), np.uint8).reshape(size, size, 3)
        out.append((m, rgb))
    return out

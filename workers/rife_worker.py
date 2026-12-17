"""RIFE in-between frames for the Rust server (src/services/transition.rs).

Usage: python rife_worker.py <LiveTalking dir>
Runs LiveTalking/avatars/rife_transition.py (RIFE 4.9; weights from RIFE_MODEL_PATH or its default places).
Protocol on stdin/stdout, little-endian:
  ready    worker -> b"RFRY" once the weights are loaded and warmed up
  request  b"RFRQ" u32 width u32 height u32 n, frame a, frame b (BGR, width*height*3 bytes each)
  reply    b"RFRE" u32 n, then n frames of the same size
Anything that is not a frame goes to stderr: stdout carries only the protocol.
"""
import os
import struct
import sys

out = os.fdopen(os.dup(sys.stdout.fileno()), "wb")
os.dup2(sys.stderr.fileno(), sys.stdout.fileno())  # prints and logging end up on stderr
sys.stdout = sys.stderr
inp = sys.stdin.buffer

livetalking = os.path.abspath(sys.argv[1])
os.chdir(livetalking)  # its logger writes livetalking.log there, as the Python app does
sys.path.insert(0, livetalking)

import numpy as np  # noqa: E402
from avatars.rife_transition import RifeTransitioner  # noqa: E402

transitioner = RifeTransitioner(mode="rife")
if not transitioner.warm_up():
    sys.exit("RIFE is unavailable (weights or CUDA): see livetalking.log")
blank = np.zeros((64, 64, 3), np.uint8)
transitioner.interpolate(blank, blank, 1)  # the first run compiles kernels
out.write(b"RFRY")
out.flush()

while True:
    head = inp.read(16)
    if len(head) < 16:
        break
    if head[:4] != b"RFRQ":
        sys.exit("unknown request")
    w, h, n = struct.unpack("<III", head[4:])
    size = w * h * 3
    a = np.frombuffer(inp.read(size), np.uint8).reshape(h, w, 3)
    b = np.frombuffer(inp.read(size), np.uint8).reshape(h, w, 3)
    frames, backend, ms = transitioner.interpolate(a, b, n)
    print(f"rife worker: {n} frames {w}x{h} by {backend} in {ms:.0f} ms", file=sys.stderr, flush=True)
    out.write(b"RFRE" + struct.pack("<I", len(frames)))
    for frame in frames:
        out.write(np.ascontiguousarray(frame, np.uint8).tobytes())
    out.flush()

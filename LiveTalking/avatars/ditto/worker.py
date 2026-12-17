"""Ditto worker process for --model ditto (runs in Ditto's venv, started by avatars/ditto/client.py).

    tools/ditto_env.sh python LiveTalking/avatars/ditto/worker.py LiveTalking/data/avatars/<id>

stdin/stdout carry avatars/ditto/protocol.py frames only; everything Ditto prints goes to stderr.
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
from avatars.ditto import protocol  # noqa: E402


def main(avatar_path):
    out = os.fdopen(os.dup(1), "wb")
    os.dup2(2, 1)  # Ditto's prints would corrupt the protocol
    from avatars.ditto import stream
    sdk = stream.load_live_sdk()
    infos, crops = stream.load_source(avatar_path)
    s = stream.DittoStream(sdk, infos, crops)
    a2m_steps = getattr(sdk.audio2motion, "sampling_timesteps", s.sampling_timesteps)
    print(
        f"ditto worker: backend=trt fast_trt={s.fast is not None} steps={s.sampling_timesteps} "
        f"a2m_steps={a2m_steps} cfg={os.path.basename(stream.CFG)} data_root={os.path.basename(stream.DATA_ROOT)} "
        f"lip_anchor={s.lip_anchor} lip_ref_frame={s.lip_ref_frame}",
        file=sys.stderr,
        flush=True,
    )
    protocol.write_ready(out, stream.SIZE, [info["M_c2o"][:2, :3] for info in infos])
    inp = sys.stdin.buffer
    slow = 0
    while True:
        msg = protocol.read_step(inp)
        if msg is None:
            break
        pcm, first, idxs = msg
        t = time.perf_counter()
        frames = s.step(pcm, first, idxs)
        protocol.write_reply(out, frames, stream.SIZE)
        dt = time.perf_counter() - t
        if dt > 0.04 * len(idxs):
            slow += 1
            print(f"ditto worker: step of {len(idxs)} frames took {dt:.3f}s (slow #{slow})", file=sys.stderr)


if __name__ == "__main__":
    main(sys.argv[1])

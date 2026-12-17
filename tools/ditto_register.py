"""Register every frame of a LiveTalking avatar for Ditto (--model ditto): writes ditto_source.pkl
(keypoints and crop matrix per frame) and ditto_crops.npy (256x256 face crops) next to its full_imgs,
so the live loop never runs a face detector.

Runs in Ditto's venv (tools/setup_ditto.sh), from the repo root:
    tools/ditto_env.sh python tools/ditto_register.py <avatar_id>
About 20 ms a frame (2450 frames ≈ 50 s).

The frames of a motion effect (layout.json entries with "lip_sync": false, written by
the avatar importer before this runs) are registered without a face: their face is not the
host's, so it is not looked at, never closed and never drawn on (speech waits for the clip to end).

Frames whose mouth is open (generated clips open it mid-clip, or the base portrait itself has
parted lips) are then re-rendered with closed lips (frame 0 when closed, else the closest-pose
closed frame; task #216, stream.close_source_mouths), so pauses never show teeth.
"Open" is what the image shows (MediaPipe inner-lip gap, stream.OPEN_FROM), not only the lip
keypoints' distance from frame 0: on a lowered head that distance is large with closed lips, and
closing those frames drew the mouth onto the chin. Registrations made before this must be redone
(--close-only refuses them).
    --keep-mouths   skip that step
    --close-only    only that step, on the avatar's existing registration
    --path DIR      the avatar directory (default LiveTalking/data/avatars/<avatar_id>)
"""
import argparse
import glob
import json
import os
import pickle
import sys
import time

import cv2
import numpy as np

LIVETALKING = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "LiveTalking")
sys.path.insert(0, LIVETALKING)
from avatars.ditto import stream  # noqa: E402

# Exit code when the first frame has no face (stream.NoFaceError); tools/import_avatar.py explains it.
NO_FACE_EXIT = 3


def save(path, infos, crops):
    """Write both files next to each other, each replaced in one step (a running worker keeps the old)."""
    with open(os.path.join(path, stream.SOURCE_FILE + ".tmp"), "wb") as f:
        pickle.dump(infos, f)
    with open(os.path.join(path, stream.CROPS_FILE + ".tmp"), "wb") as f:
        np.save(f, crops)
    os.replace(os.path.join(path, stream.SOURCE_FILE + ".tmp"), os.path.join(path, stream.SOURCE_FILE))
    os.replace(os.path.join(path, stream.CROPS_FILE + ".tmp"), os.path.join(path, stream.CROPS_FILE))


def load_layout(path):
    layout = os.path.join(path, "layout.json")
    if not os.path.exists(layout):
        return []
    with open(layout, encoding="utf-8") as f:
        return json.load(f)


def faceless_frames(path):
    """Indexes of the frames of the clips layout.json marks "lip_sync": false; none without it."""
    return {i for e in load_layout(path) if e.get("lip_sync") is False for i in range(e["start"], e["end"])}


def clip_segments(path):
    """Contiguous (start, end) frame spans of each clip in layout.json; None when absent."""
    entries = load_layout(path)
    return [(e["start"], e["end"]) for e in entries if e["start"] < e["end"]] or None


class LazyFrames:
    """Stream full_imgs from disk one frame at a time instead of holding all 1080p RGB frames
    (3000-6000 frames = 18-35 GB RAM) in memory at once. Faceless motion-effect frames after frame 0
    are not even decoded because stream.register skips them."""

    def __init__(self, files, faceless=frozenset()):
        self.files = files
        self.faceless = faceless

    def __len__(self):
        return len(self.files)

    def __iter__(self):
        for i, path in enumerate(self.files):
            if i > 0 and i in self.faceless:
                yield None
                continue
            bgr = cv2.imread(path)
            if bgr is None:
                raise ValueError(f"cannot read image frame: {path}")
            yield cv2.cvtColor(bgr, cv2.COLOR_BGR2RGB)


def main(avatar_id, path=None, keep_mouths=False, close_only=False):
    path = path or os.path.join(LIVETALKING, "data", "avatars", avatar_id)
    log = lambda s: print(s, file=sys.stderr)  # noqa: E731
    sdk = stream.load_sdk()
    t = time.time()
    if close_only:
        infos, crops = stream.load_source(path)
        crops = np.array(crops)
    else:
        files = glob.glob(os.path.join(path, "full_imgs", "*.[jpJP][pnPN]*[gG]"))
        files = sorted(files, key=lambda x: int(os.path.splitext(os.path.basename(x))[0]))
        if not files:
            raise FileNotFoundError(f"{path}/full_imgs has no frames")
        kw = sdk.default_kwargs
        crop_kwargs = {k: kw.get(k, d) for k, d in (("crop_scale", 2.3), ("crop_vx_ratio", 0),
                                                    ("crop_vy_ratio", -0.125), ("crop_flag_do_rot", True))}
        faceless = faceless_frames(path)
        if faceless:
            log(f"{avatar_id}: {len(faceless)} frames of motion effects registered without a face")
        frames = LazyFrames(files, faceless=faceless)
        infos, crops = stream.register(sdk, frames, crop_kwargs, log=log, faceless=faceless)
    if not keep_mouths:
        infos, crops, weights = stream.close_source_mouths(
            sdk, infos, crops, segments=clip_segments(path), log=log, in_place=True
        )
        log(f"{avatar_id}: closed the mouth of {sum(w > 0.01 for w in weights)} frames "
            f"({sum(w >= 0.99 for w in weights)} fully)")
    save(path, infos, crops)
    log(f"{avatar_id}: {len(infos)} frames registered in {time.time() - t:.0f}s")


def cli(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("avatar_id")
    ap.add_argument("--path")
    ap.add_argument("--keep-mouths", action="store_true")
    ap.add_argument("--close-only", action="store_true")
    a = ap.parse_args(argv)
    if a.keep_mouths and a.close_only:
        ap.error("--keep-mouths and --close-only exclude each other")
    try:
        main(a.avatar_id, a.path, a.keep_mouths, a.close_only)
    except stream.NoFaceError as exc:
        print(f"{a.avatar_id}: {exc}", file=sys.stderr)
        sys.exit(NO_FACE_EXIT)


if __name__ == "__main__":
    cli()

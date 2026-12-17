"""Ditto (antgroup/ditto-talkinghead) as a synchronous stream: audio in, lower-face renders out.

Runs in Ditto's own venv (see tools/setup_ditto.sh), never inside LiveTalking's process.
Ditto's own online pipeline (stream_pipeline_online.py) runs each stage in a thread and walks the
source video in order; here the caller feeds audio and says, frame by frame, which avatar frame
(the one the clip scheduler chose) each output frame is drawn on.

Timing: frame k of the stream is the audio samples [640 k, 640 (k + 1)). HuBERT takes 5 frames a
step with 2 frames of lookahead; the motion model takes 10 frames a step and its first step only
seeds the stream, so frame k's motion exists once the audio reaches about frame k + 27.
"""
import os
import pickle
import sys
import threading
from collections import OrderedDict
from concurrent.futures import ThreadPoolExecutor

import cv2
import numpy as np

_REPO = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
DITTO_ROOT = os.environ.get("DITTO_ROOT", os.path.join(_REPO, ".ditto", "ditto-talkinghead"))  # tools/ditto_env.sh sets it
CFG = os.path.join(DITTO_ROOT, "checkpoints/ditto_cfg/v0.4_hubert_cfg_trt_online.pkl")
DATA_ROOT = os.path.join(DITTO_ROOT, "checkpoints/ditto_trt_Ampere_Plus")
SOURCE_FILE = "ditto_source.pkl"   # per avatar: x_s_info, M_c2o of every frame
CROPS_FILE = "ditto_crops.npy"     # per avatar: the 256x256 RGB face crop of every frame
CHUNK = (3, 5, 2)                  # HuBERT online: past, current, future frames per step
FRAME_SAMPLES = 640                # 16 kHz at 25 fps
SIZE = 512                         # render size
DEFAULT_DITTO_STEPS = 20           # task #209: 20 steps on Ditto TRT keeps 0ms sync & +30% speed
FEED_FIRST = os.environ.get("DITTO_FEED_FIRST", "1") == "1"
# Ditto drives the lips relative to the source frame (relative_d): a pause shows the source frame's
# own mouth. Generated motion clips open the mouth mid-clip (tifa happy_2 grins with teeth), which
# showed as an open mouth in silence and loose b/p/m closures (task #216). The anchor moves the
# source lips to those of a closed-mouth reference frame before the audio-driven motion is added.
LIP_KEYPOINTS = [6, 12, 14, 17, 19, 20]   # Ditto's own lip rows of the 21x3 expression
LIP_ANCHOR = float(os.environ.get("DITTO_LIP_ANCHOR", "1"))      # 0 = the source frame's own lips
LIP_REF_FRAME = int(os.environ["DITTO_LIP_REF_FRAME"]) if "DITTO_LIP_REF_FRAME" in os.environ else None


def lip_anchor_delta(src_exp, ref_exp, strength):
    """Expression offset that moves the lip keypoints of src_exp `strength` of the way to ref_exp."""
    mask = np.zeros((21, 3), np.float32)
    mask[LIP_KEYPOINTS] = strength
    return (np.asarray(ref_exp, np.float32) - np.asarray(src_exp, np.float32)) * mask.reshape(1, -1)


# Anchoring the keypoints is not enough on a source whose pixels show teeth: any slight opening
# between words shows them (tifa happy_2 in comma pauses, task #216). Registration therefore
# re-renders such frames once with closed lips and keeps that as the source.
CLOSE_FROM, CLOSE_FULL = 0.0025, 0.006   # lip distance: closed sources measure <= 0.0022 on tifa


def lip_distance(src_exp, ref_exp):
    """Euclidean distance between the lip keypoints of two Ditto expressions."""
    d = (np.asarray(src_exp, np.float32) - np.asarray(ref_exp, np.float32)).reshape(21, 3)[LIP_KEYPOINTS]
    return float(np.linalg.norm(d))


def close_mouth_weight(distance):
    """0 = keep the source frame, 1 = replace its lower face with the closed-lip render."""
    return float(np.clip((distance - CLOSE_FROM) / (CLOSE_FULL - CLOSE_FROM), 0.0, 1.0))


# The lip distance alone is not a mouth opening: Ditto's expression mixes in the head pose, so a
# closed mouth on a lowered head (pitch 35-41 deg) measured 0.021-0.028 from the frontal reference
# and was "closed" onto the reference's lips, which drew the mouth 30-40 px too low on the chin.
# The opening seen in the image decides too: the inner-lip gap over the mouth width (MediaPipe 478
# points 13/14 over 78/308). Measured on 6fe04e07: closed lips 0.001-0.005 frontal, up to 0.047 on
# a lowered head; teeth show from about 0.06.
OPEN_FROM, OPEN_FULL = 0.05, 0.08
# On a frontal face near the reference head pose, parted lips already show a dark gap / teeth at
# ~0.038-0.045 (苏晚晴 neutral.png measures 0.042, while closed frontal mouths measure <= 0.02).
FRONTAL_OPEN_FROM, FRONTAL_OPEN_FULL = 0.03, 0.055
FRONTAL_CLOSE_FROM, FRONTAL_CLOSE_FULL = 0.0015, 0.0045
FRONTAL_PITCH_MAX, FRONTAL_POSE_DIFF = 28.0, 10.0
CLOSED_REF_MAX = 0.02
TIGHT_REF_MAX = 0.012
WEIGHT_SMOOTH_K = 11


def head_pose_deg(x_s_info):
    """(pitch, yaw, roll) in degrees from Ditto's 66-bin head-pose logits, or None when absent."""
    if not all(k in x_s_info for k in ("pitch", "yaw", "roll")):
        return None
    bins = np.arange(66, dtype=np.float32)
    out = []
    for k in ("pitch", "yaw", "roll"):
        v = np.asarray(x_s_info[k], np.float32)
        if v.ndim > 1 and v.shape[-1] == 66:
            e = np.exp(v - v.max(axis=-1, keepdims=True))
            p = e / e.sum(axis=-1, keepdims=True)
            out.append(float((p * bins).sum() * 3.0 - 97.5))
        else:
            out.append(float(v.flat[0]))
    return np.array(out, np.float32)


def choose_lip_ref_frame(infos, ref_frame=None):
    """Index of the closed-mouth reference frame. Frame 0 is used whenever its lips are closed
    (<= CLOSED_REF_MAX); when the base portrait itself has parted lips (苏晚晴 frame 0 is 0.042),
    picks a tightly closed frontal frame requiring the smallest jaw/lip shift from frame 0 (so an
    action smirk like shrug does not pull the chin up)."""
    if ref_frame is not None:
        return int(ref_frame)
    if LIP_REF_FRAME is not None:
        return LIP_REF_FRAME
    if not infos:
        return 0
    saved = infos[0].get("lip_ref_frame")
    if saved is not None and 0 <= int(saved) < len(infos):
        return int(saved)
    f0 = infos[0]
    if (not f0.get("no_face") and not f0.get("unmeasured")
            and f0.get("mouth_open", 0.0) <= CLOSED_REF_MAX):
        return 0
    pose0 = head_pose_deg(f0.get("x_s_info", {}))
    exp0 = f0.get("x_s_info", {}).get("exp")

    def pose_dist(d):
        pose = head_pose_deg(d.get("x_s_info", {}))
        return 0.0 if pose0 is None or pose is None else float(np.linalg.norm(pose - pose0))

    def jaw_shift(d):
        exp = d.get("x_s_info", {}).get("exp")
        return 0.0 if exp0 is None or exp is None else lip_distance(exp, exp0)

    valid = [
        (i, d, pose_dist(d), jaw_shift(d))
        for i, d in enumerate(infos)
        if not d.get("no_face") and not d.get("unmeasured")
        and "mouth_open" in d and ("unmeasured" in d or d["mouth_open"] > 0.0)
    ]
    if not valid:
        return 0
    tight = [c for c in valid if c[1]["mouth_open"] <= TIGHT_REF_MAX and c[2] <= FRONTAL_POSE_DIFF]
    closed = tight or [c for c in valid if c[1]["mouth_open"] <= CLOSED_REF_MAX and c[2] <= FRONTAL_POSE_DIFF]
    if not closed:
        closed = [c for c in valid if c[1]["mouth_open"] <= CLOSED_REF_MAX]
    if closed:
        return min(closed, key=lambda c: (round(c[3] + 0.0003 * c[2], 6), c[2], c[1]["mouth_open"], c[0]))[0]
    return min(valid, key=lambda c: (c[1]["mouth_open"] + 0.001 * c[2], c[0]))[0]


def mouth_opening(lmk478):
    """Inner-lip gap over mouth width of MediaPipe's 478 face landmarks (any 2D/3D array of them)."""
    p = np.asarray(lmk478, np.float32).reshape(-1, np.asarray(lmk478).shape[-1])[:, :2]
    width = float(np.linalg.norm(p[78] - p[308]))
    return float(np.linalg.norm(p[13] - p[14])) / width if width > 0 else 0.0


def measure_mouth_open(landmark478, img_rgb):
    """mouth_opening of img_rgb, None when MediaPipe finds no face in it (Ditto's landmark478 then
    fails on reshaping None instead of returning it)."""
    try:
        lmk478 = landmark478(img_rgb)
    except AttributeError:
        return None
    return None if lmk478 is None else mouth_opening(lmk478)


def open_mouth_weight(opening, open_from=OPEN_FROM, open_full=OPEN_FULL):
    """0 = the image shows closed lips, 1 = clearly open (teeth)."""
    return float(np.clip((opening - open_from) / (open_full - open_from), 0.0, 1.0))


def _is_frontal_match(info, ref_pose):
    if ref_pose is None:
        return False
    pose = head_pose_deg(info.get("x_s_info", {}))
    return (pose is not None and abs(pose[0]) < FRONTAL_PITCH_MAX
            and float(np.linalg.norm(pose - ref_pose)) < FRONTAL_POSE_DIFF)


def frame_open_weight(info, ref_pose=None):
    """Image mouth-opening weight for `info`, using tighter frontal thresholds when the head pose
    matches the reference frame and is not lowered."""
    if "mouth_open" not in info:
        raise ValueError("registration without mouth openings: re-run tools/ditto_register.py without --close-only")
    if _is_frontal_match(info, ref_pose):
        return open_mouth_weight(info["mouth_open"], FRONTAL_OPEN_FROM, FRONTAL_OPEN_FULL)
    return open_mouth_weight(info["mouth_open"])


def source_close_weight(info, ref_exp, ref_pose=None):
    """How much of a source frame to re-render with closed lips: its lips must be far from the
    reference's AND open in the image (info["mouth_open"], measured at registration)."""
    dist = lip_distance(info["x_s_info"]["exp"], ref_exp)
    if _is_frontal_match(info, ref_pose):
        w = float(np.clip((dist - FRONTAL_CLOSE_FROM) / (FRONTAL_CLOSE_FULL - FRONTAL_CLOSE_FROM), 0.0, 1.0))
    else:
        w = close_mouth_weight(dist)
    return w * frame_open_weight(info, ref_pose)


def face_runs(infos, segments=None):
    """Contiguous [start, end) frame runs within `segments` that have a face (`not no_face`), so
    temporal smoothing never bleeds across clip cuts or faceless frames."""
    n = len(infos)
    spans = [(0, n)] if not segments else [(max(0, s), min(n, e)) for s, e in segments if s < e]
    runs = []
    for s, e in spans:
        run_start = None
        for i in range(s, e):
            if infos[i].get("no_face"):
                if run_start is not None:
                    runs.append((run_start, i))
                    run_start = None
            elif run_start is None:
                run_start = i
        if run_start is not None:
            runs.append((run_start, e))
    return runs


def smooth_weights(weights, runs, k=WEIGHT_SMOOTH_K):
    """Moving-average smooth `weights` inside each contiguous clip run so blend alpha and lip_anchor
    never jump frame-to-frame across noisy landmark thresholds."""
    out = np.array(weights, np.float32)
    hk = k // 2
    if hk <= 0:
        return out
    for s, e in runs:
        seg = out[s:e].copy()
        m = len(seg)
        if m > 1:
            out[s:e] = [seg[max(0, i - hk):min(m, i + hk + 1)].mean() for i in range(m)]
    return out


def close_source_mouths(sdk, infos, crops, ref_frame=None, passes=2, segments=None, log=print, in_place=False):
    """Re-render source frames whose lips are open toward a natural-jaw closed reference frame,
    blended smoothly across time within each clip segment, then re-smooth `x_s_info` per clip so
    neither `lip_anchor` nor `x_s_info["exp"]` bounces frame-to-frame."""
    import copy
    from core.atomic_components.avatar_registrar import smooth_x_s_info_lst
    from core.atomic_components.motion_stitch import transform_keypoint
    from avatars.ditto import paste
    if not in_place:
        infos, crops = copy.deepcopy(infos), np.array(crops)
    for d in infos:
        d.pop("lip_ref_frame", None)
    ref_frame = choose_lip_ref_frame(infos, ref_frame)
    if ref_frame != 0:
        log(f"frame 0 mouth is open ({infos[0].get('mouth_open', 0.0):.4f}); "
            f"closing to frame {ref_frame} ({infos[ref_frame].get('mouth_open', 0.0):.4f})")
    if infos:
        infos[0]["lip_ref_frame"] = ref_frame
    mask = cv2.resize(paste.MASK, (crops.shape[2], crops.shape[1]), interpolation=cv2.INTER_AREA)[..., None]
    lip = np.zeros((21, 3), bool)
    lip[LIP_KEYPOINTS] = True
    lip = lip.reshape(1, -1)
    s2i, stitch = sdk.avatar_registrar.source2info, sdk.motion_stitch.stitch_net
    ref_raw = s2i._get_kp_info(_bchw(crops[ref_frame]))["exp"]
    infos[ref_frame]["x_s_info"]["exp"] = np.where(
        lip, ref_raw, infos[ref_frame]["x_s_info"]["exp"]
    ).astype(infos[ref_frame]["x_s_info"]["exp"].dtype)
    ref_exp = infos[ref_frame]["x_s_info"]["exp"].copy()
    ref_pose = head_pose_deg(infos[ref_frame]["x_s_info"])
    for i, d in enumerate(infos):
        if not d.get("no_face") and frame_open_weight(d, ref_pose) > 0:
            raw = s2i._get_kp_info(_bchw(crops[i]))["exp"]
            d["x_s_info"]["exp"] = np.where(lip, raw, d["x_s_info"]["exp"]).astype(d["x_s_info"]["exp"].dtype)
    raw_weights = [0.0 if d.get("no_face") else source_close_weight(d, ref_exp, ref_pose) for d in infos]
    runs = face_runs(infos, segments)
    weights = smooth_weights(raw_weights, runs).tolist()
    todo = [i for i, w in enumerate(weights) if w > 0.01]
    log(f"closing mouths: {len(todo)} frames across {len(runs)} clip runs ({passes} uniform passes)")
    for i, d in enumerate(infos):
        d["lip_anchor"] = weights[i]
    for i in todo:
        w = weights[i]
        orig_crop = crops[i].copy()
        c_work = orig_crop.copy()
        xs_work = copy.deepcopy(infos[i]["x_s_info"])
        orig_delta = lip_anchor_delta(xs_work["exp"], ref_exp, 1.0)
        for p in range(passes):
            target = copy.deepcopy(xs_work)
            target["exp"] = xs_work["exp"] + lip_anchor_delta(xs_work["exp"], ref_exp, 1.0) + (0.35 * p) * orig_delta
            x_s = transform_keypoint(xs_work)
            x_d = stitch(x_s, transform_keypoint(target))
            render = sdk.decode_f3d(sdk.warp_f3d(s2i._get_f3d(_bchw(c_work)), x_s, x_d))
            render = np.clip(render + 0.5, 0, 255).astype(np.uint8) if render.dtype != np.uint8 else render
            c_work = cv2.resize(render, crops.shape[2:0:-1], interpolation=cv2.INTER_AREA)
            if p + 1 < passes:
                m_exp = s2i._get_kp_info(_bchw(c_work))["exp"]
                xs_work["exp"] = np.where(lip, m_exp, xs_work["exp"]).astype(xs_work["exp"].dtype)
        a = mask * w
        crops[i] = np.clip(c_work.astype(np.float32) * a + orig_crop.astype(np.float32) * (1 - a) + 0.5, 0, 255).astype(np.uint8)
        measured = s2i._get_kp_info(_bchw(crops[i]))["exp"]
        infos[i]["x_s_info"]["exp"] = np.where(lip, measured, infos[i]["x_s_info"]["exp"]).astype(infos[i]["x_s_info"]["exp"].dtype)
        opening = measure_mouth_open(s2i.landmark478,
                                     cv2.resize(crops[i], (SIZE, SIZE), interpolation=cv2.INTER_CUBIC))
        if opening is not None:
            infos[i]["mouth_open"] = opening
    smo_k = sdk.default_kwargs.get("smo_k_s", 13)
    for s, e in runs:
        if e - s > 1:
            smooth = smooth_x_s_info_lst([infos[i]["x_s_info"] for i in range(s, e)], smo_k=smo_k)
            for i, sm in zip(range(s, e), smooth):
                infos[i]["x_s_info"] = sm
    return infos, crops, weights


_TRT_PATCHED = False


def _install_trt_buffer_reuse():
    """Patch Ditto's TRTWrapper.setup to reuse existing GPU buffers when input shapes are unchanged.

    Unpatched TRTWrapper calls cudart.cudaFree + cudart.cudaMalloc on every wav2feat and 20-step
    audio2motion diffusion call (~460 synchronous CUDA alloc/free hypercalls per second of speech),
    which stalls WDDM /dev/dxg queues on WSL2.
    """
    global _TRT_PATCHED
    if _TRT_PATCHED:
        return
    if DITTO_ROOT not in sys.path:
        sys.path.insert(0, DITTO_ROOT)
    from core.utils import tensorrt_utils as tu

    orig_setup = tu.TRTWrapper.setup

    def _fast_setup(self, input_data: dict = {}) -> None:
        if (
            self.buffer
            and not self.output_allocator_map
            and all(
                name in self.buffer
                and tuple(data.shape) == tuple(self.buffer[name][0].shape)
                and data.dtype == self.buffer[name][0].dtype
                for name, data in input_data.items()
            )
        ):
            for name, data in input_data.items():
                np.copyto(self.buffer[name][0], data)
                if self.engine.get_tensor_location(name) != tu.trt.TensorLocation.DEVICE:
                    self.context.set_tensor_address(name, self.buffer[name][0].ctypes.data)
            return
        return orig_setup(self, input_data)

    tu.TRTWrapper.setup = _fast_setup
    _TRT_PATCHED = True


def load_sdk():
    """Ditto's full StreamSDK (includes face detector & landmark models for offline registration)."""
    _install_trt_buffer_reuse()
    from stream_pipeline_online import StreamSDK
    return StreamSDK(CFG, DATA_ROOT)


def load_live_sdk():
    """Lean StreamSDK for live lip-sync worker: loads only AppearanceExtractor from AvatarRegistrar,
    skipping 5 offline face-detection/landmark/motion-extractor engines (~250 MB VRAM + ~265 MB RAM)."""
    import types

    _install_trt_buffer_reuse()
    from core.atomic_components.audio2motion import Audio2Motion
    from core.atomic_components.cfg import parse_cfg
    from core.atomic_components.condition_handler import ConditionHandler
    from core.atomic_components.decode_f3d import DecodeF3D
    from core.atomic_components.motion_stitch import MotionStitch
    from core.atomic_components.warp_f3d import WarpF3D
    from core.atomic_components.wav2feat import Wav2Feat
    from core.models.appearance_extractor import AppearanceExtractor

    ar_cfg, ch_cfg, lmdm_cfg, st_cfg, warp_cfg, dec_cfg, w2f_cfg, def_kw = parse_cfg(CFG, DATA_ROOT, {})
    s2i = types.SimpleNamespace(appearance_extractor=AppearanceExtractor(**ar_cfg["appearance_extractor_cfg"]))
    return types.SimpleNamespace(
        default_kwargs=def_kw,
        avatar_registrar=types.SimpleNamespace(source2info=s2i),
        condition_handler=ConditionHandler(**ch_cfg),
        audio2motion=Audio2Motion(lmdm_cfg),
        motion_stitch=MotionStitch(st_cfg),
        warp_f3d=WarpF3D(warp_cfg),
        decode_f3d=DecodeF3D(dec_cfg),
        wav2feat=Wav2Feat(**w2f_cfg),
    )


# A tracked crop this far from the size of the last detected face has lost the face: a host turning
# round shrank 苏晚晴's from 428 px to 9-77 px, and the track drifted on through two more clips.
TRACK_JUMP = 0.25


def crop_frame(s2i, rgb, last_lmk, ref_side, crop_kwargs):
    """Ditto's crop of one frame: tracked from the frame before (last_lmk), or detected afresh for
    the first frame and whenever the tracked crop's size is off ref_side (the last detected face's)
    by more than TRACK_JUMP. Returns (img_crop, M_c2o, lmk, side in frame px, detected), or None when
    no face is found."""
    got = s2i._crop(rgb, last_lmk=last_lmk, **crop_kwargs)
    detected = last_lmk is None
    if got is not None and not detected and ref_side:
        side = float(np.hypot(*got[1][0, :2])) * 512
        if abs(side - ref_side) > TRACK_JUMP * ref_side:
            got, detected = s2i._crop(rgb, last_lmk=None, **crop_kwargs), True
    if got is None:
        return None
    img_crop, m_c2o, lmk = got
    return img_crop, m_c2o, lmk, float(np.hypot(*m_c2o[0, :2])) * 512, detected


class NoFaceError(ValueError):
    """The avatar's first frame has no face Ditto can find (a cat host, say): nothing to track from."""


def register(sdk, frames_rgb, crop_kwargs, log=print, faceless=frozenset()):
    """Source info of every avatar frame, tracking landmarks frame to frame like Ditto does for a
    video (crop_frame). Returns (info list of {x_s_info, M_c2o, mouth_open}, crops uint8
    [n, 256, 256, 3]). A frame with no face (the host turned away) repeats the frame before it, with
    "no_face": DittoStream never draws a mouth on it. The frames in `faceless` (a motion effect's,
    whose face is not the host's) are taken as having none without being looked at."""
    if 0 in faceless:
        raise ValueError("the first frame cannot be faceless: nothing to track from")
    from core.atomic_components.avatar_registrar import smooth_x_s_info_lst
    s2i = sdk.avatar_registrar.source2info
    total = len(frames_rgb) if hasattr(frames_rgb, "__len__") else None
    crops_arr = np.empty((total, 256, 256, 3), dtype=np.uint8) if total else None
    infos, crops, last, ref_side, unmeasured, n_faceless, redetected = [], [], None, None, 0, 0, 0
    for i, rgb in enumerate(frames_rgb):
        got = None if i in faceless else crop_frame(s2i, rgb, last, ref_side, crop_kwargs)
        if got is None:
            if not infos:
                raise NoFaceError(f"no face in frame {i}, the first: nothing to track from")
            infos.append({**infos[-1], "mouth_open": 0.0, "no_face": True})
            if crops_arr is not None:
                crops_arr[i] = crops_arr[i - 1]
            else:
                crops.append(crops[-1])
            last, n_faceless = None, n_faceless + 1  # the next frame is detected afresh
            continue
        img_crop, m_c2o, lmk, side, detected = got
        if detected:
            ref_side, redetected = side, redetected + (i > 0)
        rgb256 = cv2.resize(img_crop, (256, 256), interpolation=cv2.INTER_AREA)
        x_s_info = s2i._get_kp_info(_bchw(rgb256))
        opening = measure_mouth_open(s2i.landmark478, img_crop)
        unmeasured += opening is None
        # unmeasured counts as closed: the frame is then kept as it is, never redrawn
        entry = {"x_s_info": x_s_info, "M_c2o": m_c2o, "mouth_open": opening or 0.0}
        if opening is None:
            entry["unmeasured"] = True
        infos.append(entry)
        if crops_arr is not None:
            crops_arr[i] = rgb256
        else:
            crops.append(rgb256)
        last = lmk
        if i % 200 == 0:
            log(f"registered {i}/{total if total is not None else '?'}")
    if redetected or n_faceless:
        log(f"face detected afresh in {redetected} frames, none found in {n_faceless} (not drawn on)")
    if unmeasured:
        log(f"no face landmarks in {unmeasured} frames: their mouths are kept as they are")
    # Ditto smooths a source video's keypoints (13 frames); clips are contiguous in the pack
    smooth = smooth_x_s_info_lst([d["x_s_info"] for d in infos], smo_k=sdk.default_kwargs.get("smo_k_s", 13))
    for d, s in zip(infos, smooth):
        d["x_s_info"] = s
    return infos, (crops_arr[:len(infos)] if crops_arr is not None else np.stack(crops))


def _bchw(rgb256):
    return (rgb256.astype(np.float32) / 255.0)[None].transpose(0, 3, 1, 2)


def load_source(avatar_path):
    with open(os.path.join(avatar_path, SOURCE_FILE), "rb") as f:
        infos = pickle.load(f)
    crops = np.load(os.path.join(avatar_path, CROPS_FILE), mmap_mode="r")
    if len(infos) != len(crops):
        raise ValueError(f"{avatar_path}: {len(infos)} source infos for {len(crops)} crops, re-run ditto_register")
    return infos, crops


class DittoStream:
    def __init__(self, sdk, infos, crops, fs_cache=None):
        if fs_cache is None:
            default_cache = "16" if os.path.exists("/dev/dxg") else "64"
            fs_cache = int(os.environ.get("DITTO_FS_CACHE", default_cache))
        self.sdk = sdk
        self.infos, self.crops = infos, crops
        self.faceless = {i for i, info in enumerate(infos) if info.get("no_face")}
        self.fs_cache, self.fs_cache_size = OrderedDict(), fs_cache
        kw = dict(sdk.default_kwargs)
        a2m = sdk.audio2motion
        sdk.condition_handler.setup(None, kw.get("emo", 4), eye_f0_mode=kw.get("eye_f0_mode", False),
                                    ch_info=kw.get("ch_info"))
        self.sampling_timesteps = int(os.environ.get("DITTO_STEPS", DEFAULT_DITTO_STEPS))
        a2m.setup(sdk.condition_handler.x_s_info_0, overlap_v2=kw.get("overlap_v2", 10),
                  fix_kp_cond=kw.get("fix_kp_cond", 0), fix_kp_cond_dim=kw.get("fix_kp_cond_dim"),
                  sampling_timesteps=self.sampling_timesteps, online_mode=True,
                  v_min_max_for_clip=kw.get("v_min_max_for_clip"), smo_k_d=kw.get("smo_k_d", 3))
        # a video source: only the expression is driven, the head pose stays the frame's own
        sdk.motion_stitch.setup(N_d=-1, use_d_keys=kw.get("use_d_keys"), relative_d=kw.get("relative_d", True),
                                drive_eye=kw.get("drive_eye"), delta_eye_arr=kw.get("delta_eye_arr"),
                                delta_eye_open_n=kw.get("delta_eye_open_n", 0),
                                fade_out_keys=kw.get("fade_out_keys", ("exp",)), fade_type=kw.get("fade_type", ""),
                                flag_stitching=kw.get("flag_stitching", True), is_image_flag=False,
                                x_s_info=infos[0]["x_s_info"], d0=None, ch_info=kw.get("ch_info"),
                                overall_ctrl_info=kw.get("overall_ctrl_info", {}))
        self.lip_anchor = LIP_ANCHOR
        self.lip_ref_frame = choose_lip_ref_frame(infos)
        self.lip_ref_exp = infos[self.lip_ref_frame]["x_s_info"]["exp"]
        self.seq_frames, self.valid = a2m.seq_frames, a2m.valid_clip_len
        overlap = kw.get("overlap_v2", 10)
        self.audio_feat = sdk.wav2feat.wav2feat(np.zeros(overlap * FRAME_SAMPLES, np.float32), sr=16000)
        self.cond_idx_start = -len(self.audio_feat)
        self.pending_feat = np.zeros((0, sdk.wav2feat.feat_dim), np.float32)
        self.audio = np.zeros(CHUNK[0] * FRAME_SAMPLES, np.float32)  # Ditto pads 3 frames in front
        self.split_len = sum(CHUNK) * FRAME_SAMPLES + 80
        self.hop = CHUNK[1] * FRAME_SAMPLES
        self.local_idx = self.global_idx = 0
        self.kp_seq = None
        self.kp_valid_start = None
        self.motions = {}      # stream frame -> x_d_info
        self.next_motion = 0   # frame number of the next motion made
        self.lock = threading.Lock()  # motions: feed() adds in one thread, render pops in another
        # On WSL2 (/dev/dxg), keep all CUDA/TensorRT work on the main thread to avoid WDDM multi-thread
        # context contention (~110 ms per 4-frame step = 36 fps, well ahead of 25 fps real-time).
        self.single_thread = os.environ.get(
            "DITTO_SINGLE_THREAD", "1" if os.path.exists("/dev/dxg") else "0"
        ) == "1"
        # one thread per stage, like Ditto's own pipeline: the TensorRT calls overlap on the GPU
        self.pool = None if self.single_thread else {
            k: ThreadPoolExecutor(1, thread_name_prefix=f"ditto-{k}") for k in ("feed", "warp", "decode")
        }
        self.fast = None
        if os.environ.get("DITTO_FAST", "1") == "1":  # 0: Ditto's own TensorRT calls (slower)
            self._setup_fast()

    RING = 12  # warp outputs in flight: more than the frames of one step

    def _setup_fast(self):
        from avatars.ditto import fast_trt
        sdk = self.sdk

        def eng(wrapper):
            ctx = getattr(wrapper, "context", None)
            if ctx is not None:
                wrapper.context = None
            return fast_trt.Engine(wrapper.engine, context=ctx)

        self.fast = {"warp": eng(sdk.warp_f3d.warp_net.model), "decode": eng(sdk.decode_f3d.decoder.model),
                     "appearance": eng(sdk.avatar_registrar.source2info.appearance_extractor.model)}
        sdk.motion_stitch.stitch_net = fast_trt.FastStitch(eng(sdk.motion_stitch.stitch_net.model))
        self.ring = [self.fast["warp"].new_buffer("out") for _ in range(self.RING)]
        self.ring_i = 0
        self.fs_pool = [self.fast["appearance"].new_buffer("pred") for _ in range(self.fs_cache_size)]
        self.fs_dev = OrderedDict()  # avatar frame -> f_s on the GPU (8 MB each)

    def feed(self, pcm):
        """Append audio; make every HuBERT step and motion step it allows."""
        self.audio = np.concatenate([self.audio, np.asarray(pcm, np.float32)])
        while len(self.audio) >= self.split_len:
            feat = self.sdk.wav2feat(self.audio[:self.split_len], chunksize=CHUNK)
            self.audio = self.audio[self.hop:]
            self.pending_feat = np.concatenate([self.pending_feat, feat], 0)
            if len(self.pending_feat) >= self.valid:
                self.audio_feat = np.concatenate([self.audio_feat, self.pending_feat], 0)
                self.pending_feat = self.pending_feat[:0]
                self._motion_steps()

    def _motion_steps(self):
        a2m = self.sdk.audio2motion
        while True:
            aud_feat = self.audio_feat[self.local_idx:self.local_idx + self.seq_frames]
            if len(aud_feat) < self.seq_frames:
                break
            cond = self.sdk.condition_handler(aud_feat, self.global_idx + self.cond_idx_start)[None]
            self.kp_seq = a2m(cond, self.kp_seq)
            if self.kp_valid_start is None:  # first step seeds the stream (d0), makes no frames
                self.kp_valid_start = self.kp_seq.shape[1] - a2m.fuse_length
                self.sdk.motion_stitch.d0 = a2m.cvt_fmt(self.kp_seq[0:1])[0]
            else:
                valid = self.kp_seq[:, self.kp_valid_start:self.kp_valid_start + self.valid]
                with self.lock:
                    for x_d in a2m.cvt_fmt(valid):
                        self.motions[self.next_motion] = x_d
                        self.next_motion += 1
                self.kp_valid_start += self.valid
            self.local_idx += self.valid
            self.global_idx += self.valid
            if self.kp_seq.shape[1] > self.seq_frames * 2:
                cut = self.kp_seq.shape[1] - self.seq_frames * 2
                self.kp_seq = self.kp_seq[:, cut:]
                self.kp_valid_start -= cut
        if len(self.audio_feat) > self.seq_frames * 2:
            cut = len(self.audio_feat) - self.seq_frames * 2
            self.audio_feat = self.audio_feat[cut:]
            self.local_idx -= cut

    def _f_s_device(self, idx):
        buf = self.fs_dev.get(idx)
        if buf is not None:
            self.fs_dev.move_to_end(idx)
            return buf
        app = self.fast["appearance"]
        if self.fs_pool:
            buf = self.fs_pool.pop()
        elif len(self.fs_dev) >= self.fs_cache_size:
            buf = self.fs_dev.popitem(last=False)[1]
        else:
            buf = app.new_buffer("pred")
        app.run({"image": _bchw(np.asarray(self.crops[idx]))}, out_device={"pred": buf})
        self.fs_dev[idx] = buf
        return buf

    def _f_s(self, idx):
        fs = self.fs_cache.get(idx)
        if fs is None:
            fs = self.sdk.avatar_registrar.source2info._get_f3d(_bchw(np.asarray(self.crops[idx])))
            self.fs_cache[idx] = fs
            if len(self.fs_cache) > self.fs_cache_size:
                self.fs_cache.popitem(last=False)
        else:
            self.fs_cache.move_to_end(idx)
        return fs

    def _take_motion(self, frame):
        with self.lock:
            x_d = self.motions.pop(frame, None)
            for old in [k for k in self.motions if k < frame]:  # frames the caller skipped
                del self.motions[old]
        return x_d

    def _warp(self, x_d, idx):
        info = self.infos[idx]
        ctrl = {}
        # only frames registration found open (info["lip_anchor"]); a closed mouth keeps its own
        # lips, which on a lowered head are not the frontal reference's (see OPEN_FROM)
        strength = self.lip_anchor * info.get("lip_anchor", 1.0)
        if strength:
            ctrl["delta_exp"] = lip_anchor_delta(info["x_s_info"]["exp"], self.lip_ref_exp, strength)
        x_s, x_d = self.sdk.motion_stitch(info["x_s_info"], x_d, **ctrl)
        if self.fast is None:
            return self.sdk.warp_f3d(self._f_s(idx), x_s, x_d)
        slot = self.ring[self.ring_i % self.RING]
        self.ring_i += 1
        self.fast["warp"].run({"feature_3d": self._f_s_device(idx), "kp_source": x_s, "kp_driving": x_d},
                              out_device={"out": slot})
        return slot

    def _decode(self, f3d, idx):
        if self.fast is None:
            img = self.sdk.decode_f3d(f3d)
        else:
            out = self.fast["decode"].run({"feature": f3d}, ["output"])["output"]
            img = np.transpose(out[0], (1, 2, 0)).clip(0, 1) * 255
        rgb = np.clip(img + 0.5, 0, 255).astype(np.uint8)
        return self.infos[idx]["M_c2o"][:2, :3].astype(np.float32), rgb

    def step(self, pcm, first, idxs):
        """Feed pcm, and render stream frames first, first + 1, ... on avatar frames idxs: each item
        (M_c2o 2x3, RGB uint8 512x512), or None for a frame before 0, whose motion is not made yet,
        or whose avatar frame is -1 (not drawn: settings 画质 below high renders every other frame).
        The frames rendered use motions from earlier steps, so feeding runs alongside."""
        if len(idxs) >= self.RING:
            raise ValueError(f"at most {self.RING - 1} frames a step, got {len(idxs)}")
        if getattr(self, "single_thread", False):
            self.feed(pcm)
            out = []
            for i, idx in enumerate(idxs):
                x_d = self._take_motion(first + i) if first + i >= 0 else None
                if x_d is None or idx < 0 or int(idx) in self.faceless:
                    out.append(None)
                else:
                    out.append(self._decode(self._warp(x_d, int(idx)), int(idx)))
            return out
        feeding = self.pool["feed"].submit(self.feed, pcm)
        if FEED_FIRST:  # this step's audio may already finish the motions rendered now: D is B frames less
            feeding.result()
        jobs = []
        for i, idx in enumerate(idxs):
            x_d = self._take_motion(first + i) if first + i >= 0 else None
            if x_d is None or idx < 0 or int(idx) in self.faceless:
                jobs.append(None)
                continue
            warped = self.pool["warp"].submit(self._warp, x_d, int(idx))
            jobs.append(self.pool["decode"].submit(lambda w=warped, j=int(idx): self._decode(w.result(), j)))
        out = [j.result() if j is not None else None for j in jobs]
        feeding.result()
        return out

    def render(self, frame, idx):
        """One frame without the pipeline (tests, offline use)."""
        x_d = self._take_motion(frame)
        return None if x_d is None else self._decode(self._warp(x_d, idx), idx)

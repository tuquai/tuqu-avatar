import io
import os
import sys
import unittest
from pathlib import Path

import numpy as np

REPO_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT))

from avatars.ditto import paste, protocol  # noqa: E402


class ProtocolTest(unittest.TestCase):
    def test_step_round_trip(self):
        buf = io.BytesIO()
        protocol.write_step(buf, np.arange(6, dtype=np.float32), -3, [7, 8])
        buf.seek(0)
        pcm, first, idxs = protocol.read_step(buf)
        self.assertEqual((pcm.tolist(), first, idxs.tolist()), ([0, 1, 2, 3, 4, 5], -3, [7, 8]))

    def test_ready_carries_where_each_frame_has_its_face(self):
        buf = io.BytesIO()
        places = np.arange(12, dtype=np.float32).reshape(2, 2, 3)
        protocol.write_ready(buf, 4, places)
        buf.seek(0)
        size, got = protocol.read_ready(buf)
        self.assertEqual(size, 4)
        np.testing.assert_array_equal(got, places)

    def test_end_of_input_reads_as_none(self):
        self.assertIsNone(protocol.read_step(io.BytesIO()))

    def test_reply_keeps_missing_frames(self):
        buf = io.BytesIO()
        rgb = np.full((4, 4, 3), 9, np.uint8)
        protocol.write_reply(buf, [None, (np.eye(3)[:2], rgb)], 4)
        buf.seek(0)
        out = protocol.read_reply(buf, 4)
        self.assertIsNone(out[0])
        np.testing.assert_array_equal(out[1][1], rgb)
        np.testing.assert_allclose(out[1][0], np.eye(3)[:2])

    def test_truncated_pipe_is_an_error(self):
        buf = io.BytesIO()
        protocol.write_step(buf, np.zeros(4, np.float32), 0, [1])
        with self.assertRaises(EOFError):
            protocol.read_step(io.BytesIO(buf.getvalue()[:-2]))


FAKE_WORKER = """
import sys, numpy as np
sys.path.insert(0, {root!r})
from avatars.ditto import protocol
out = sys.stdout.buffer
protocol.write_ready(out, 2, np.zeros((3, 2, 3), np.float32))
steps = 0
while (msg := protocol.read_step(sys.stdin.buffer)) is not None:
    pcm, first, idxs = msg
    steps += 1
    if steps == {die_at}:
        sys.exit(3)
    frames = [None if first + i < 0 else (np.eye(3)[:2], np.full((2, 2, 3), first + i, np.uint8))
              for i in range(len(idxs))]
    protocol.write_reply(out, frames, 2)
"""


class ClientTest(unittest.TestCase):
    """DittoClient against a fake worker: frames 3 behind, 2 frames a step."""

    def make_client(self, die_at=0):
        import tempfile
        from avatars.ditto import client as client_mod
        script = tempfile.NamedTemporaryFile("w", suffix=".py", delete=False)
        script.write(FAKE_WORKER.format(root=str(REPO_ROOT), die_at=die_at))
        script.close()
        self.addCleanup(os.unlink, script.name)

        class Fake(client_mod.DittoClient):
            def command(self):
                return [sys.executable, script.name]
        c = Fake("unused", log=lambda s: None)
        self.addCleanup(c.close)
        return c

    def frame_numbers(self, frames):
        return [None if f is None else int(f[1][0, 0, 0]) for f in frames]

    def test_frames_are_the_delay_behind_the_audio_fed(self):
        c = self.make_client()
        got = [self.frame_numbers(c.step(np.zeros(1280, np.float32), [0, 0], 3)) for _ in range(3)]
        self.assertEqual(got, [[None, None], [None, 0], [1, 2]])

    def test_a_dead_worker_is_restarted_and_its_stream_starts_over(self):
        from avatars.ditto import client as client_mod
        c = self.make_client(die_at=2)
        c.step(np.zeros(1280, np.float32), [0, 0], 3)
        client_mod.RESTART_WAIT, saved = 0.0, client_mod.RESTART_WAIT
        try:
            self.assertEqual(c.step(np.zeros(1280, np.float32), [0, 0], 3), [None, None])  # dies here
        finally:
            client_mod.RESTART_WAIT = saved
        self.assertEqual(c.fed, 0)
        self.assertEqual(self.frame_numbers(c.step(np.zeros(1280, np.float32), [0, 0], 3)), [None, None])


class LipSyncOwnerTest(unittest.TestCase):
    """One Ditto stream: one session at a time feeds it (the others play the clips), the one that
    speaks."""

    def make(self):
        from avatars.ditto.client import LipSyncOwner
        self.now = 0.0
        return LipSyncOwner(log=lambda s: None, clock=lambda: self.now)

    def test_a_silent_session_does_not_take_the_lip_sync(self):
        owner = self.make()
        a, b = object(), object()
        self.assertEqual([owner.claim(a, False), owner.claim(b, False), owner.claim(a, False)],
                         [True, False, True])

    def test_a_speaking_session_takes_it_from_a_silent_one(self):
        from avatars.ditto.client import HOLD_AFTER_SPEECH
        owner = self.make()
        a, b = object(), object()
        owner.claim(a, False)
        self.now = HOLD_AFTER_SPEECH + 0.1
        self.assertEqual([owner.claim(b, True), owner.claim(a, False)], [True, False])

    def test_a_session_that_just_spoke_keeps_it(self):
        from avatars.ditto.client import HOLD_AFTER_SPEECH
        owner = self.make()
        a, b = object(), object()
        owner.claim(a, True)
        self.now = HOLD_AFTER_SPEECH - 0.1
        self.assertFalse(owner.claim(b, True))

    def test_a_released_lip_sync_goes_to_the_next_session(self):
        owner = self.make()
        a, b = object(), object()
        owner.claim(a, True)
        owner.release(a)
        self.assertTrue(owner.claim(b, False))

    def test_releasing_a_session_that_does_not_hold_it_changes_nothing(self):
        owner = self.make()
        a, b = object(), object()
        owner.claim(a, True)
        owner.release(b)
        self.assertFalse(owner.claim(b, False))

    def test_a_session_that_stopped_stepping_loses_the_lip_sync(self):
        from avatars.ditto.client import STALE_OWNER
        owner = self.make()
        a, b = object(), object()
        owner.claim(a, True)
        self.now = STALE_OWNER + 0.1
        self.assertTrue(owner.claim(b, False))


class PasteTest(unittest.TestCase):
    """Ditto's crop is placed at frame (100, 50) at scale 1."""

    def setUp(self):
        self.frame = np.full((700, 600, 3), 60, np.uint8)
        self.m_c2o = np.array([[1, 0, 100], [0, 1, 50]], np.float32)  # crop → frame
        self.render = np.full((512, 512, 3), 200, np.uint8)
        self.render[380:410, 240:268] = (255, 0, 0)  # a red mark (RGB) at the mouth

    def test_outside_the_lower_face_is_the_native_frame(self):
        out = paste.paste_lower(self.frame, self.render, self.m_c2o)
        self.assertTrue((out[:330] == 60).all())  # above the nose and its feather (crop y < 280)

    def test_neck_and_collar_stay_native(self):
        out = paste.paste_lower(self.frame, self.render, self.m_c2o)
        self.assertTrue((out[560:] == 60).all())  # crop y >= 510: below the chin and its feather

    def test_mouth_shows_the_render_unchanged(self):
        # a colour offset fitted per frame on the edge (hair, collar) made the area flicker
        out = paste.paste_lower(self.frame, self.render, self.m_c2o)
        # crop (254, 395) is frame (354, 445): inside the red mark; crop (290, 395) is plain render
        self.assertEqual(out[445, 354].tolist(), [0, 0, 255])
        self.assertEqual(out[445, 390].tolist(), [200, 200, 200])

    def test_original_lip_line_is_absent_in_both_quality_modes(self):
        self.frame[:] = 128
        self.frame[400, 310:400] = 60  # crop y=350, thin closed-lip edge
        self.render[:] = 128
        for detail in (True, False):
            with self.subTest(detail=detail):
                out = paste.paste_lower(self.frame, self.render, self.m_c2o, detail=detail)
                self.assertTrue((out[400, 310:400] == 128).all())

    def test_the_area_follows_the_crop(self):
        moved = np.array([[1, 0, 150], [0, 1, 50]], np.float32)
        out = paste.paste_lower(self.frame, self.render, moved)
        self.assertEqual(out[445, 404].tolist(), [0, 0, 255])
        self.assertEqual(out[445, 354].tolist(), [200, 200, 200])


AVATAR = REPO_ROOT / "data" / "avatars" / "大肥鱼"
DITTO_VENV = Path(os.environ.get("DITTO_HOME") or REPO_ROOT.parent / ".ditto") / ".venv" / "bin" / "python"


@unittest.skipUnless(DITTO_VENV.exists() and (AVATAR / "ditto_source.pkl").exists(),
                     "needs Ditto's venv (tools/setup_ditto.sh) and a registered avatar (tools/ditto_register.py)")
class SkippedFrameTest(unittest.TestCase):
    """step() with avatar frame -1: the frame's motion is used up, nothing is drawn (settings 画质
    below high renders every other frame; the caller shows the one before)."""

    def setUp(self):
        import threading
        from concurrent.futures import ThreadPoolExecutor
        from avatars.ditto import stream

        class Drawn(stream.DittoStream):
            def __init__(self):  # the step logic only: no SDK, motions 0..5 already made
                self.motions = {i: f"motion {i}" for i in range(6)}
                self.faceless = set()
                self.lock = threading.Lock()
                self.pool = {k: ThreadPoolExecutor(1) for k in ("feed", "warp", "decode")}

            def feed(self, pcm):
                pass

            def _warp(self, x_d, idx):
                return x_d

            def _decode(self, warped, idx):
                return warped, idx

        self.stream = Drawn()

    def test_a_skipped_frame_is_not_drawn(self):
        got = self.stream.step(np.zeros(0, np.float32), 0, np.array([5, -1, 7, -1], np.int32))
        self.assertEqual(got, [("motion 0", 5), None, ("motion 2", 7), None])

    def test_a_skipped_frame_uses_up_its_motion(self):
        self.stream.step(np.zeros(0, np.float32), 0, np.array([5, -1], np.int32))
        self.assertEqual(sorted(self.stream.motions), [2, 3, 4, 5])

    def test_a_frame_without_a_face_is_not_drawn(self):
        self.stream.faceless = {7}  # the host turned away: registration found no face to draw on
        got = self.stream.step(np.zeros(0, np.float32), 0, np.array([5, 7], np.int32))
        self.assertEqual(got, [("motion 0", 5), None])
        self.assertEqual(sorted(self.stream.motions), [2, 3, 4, 5])


class CropTrackTest(unittest.TestCase):
    """crop_frame: Ditto tracks a video's face from the frame before; when the crop jumps in size the
    track is lost (a host turning round), so the face is detected afresh, or the frame has none."""

    class S2I:
        def __init__(self, tracked=400.0, detected=400.0):
            self.tracked, self.detected, self.calls = tracked, detected, []

        def _crop(self, img, last_lmk=None, **kw):
            side = self.detected if last_lmk is None else self.tracked
            self.calls.append("detect" if last_lmk is None else "track")
            if side is None:
                return None  # Ditto's _crop when its detector finds no face
            m = np.array([[side / 512, 0, 10], [0, side / 512, 20], [0, 0, 1]], np.float32)
            return np.zeros((512, 512, 3), np.uint8), m, f"lmk {side:.0f}"

    def setUp(self):
        from avatars.ditto import stream
        self.stream = stream

    def crop(self, s2i, last="lmk", ref=400.0):
        return self.stream.crop_frame(s2i, np.zeros((8, 8, 3), np.uint8), last, ref, {})

    def test_a_steady_track_is_kept(self):
        s2i = self.S2I(tracked=430.0)
        got = self.crop(s2i)
        self.assertEqual((got[2], got[3], got[4]), ("lmk 430", 430.0, False))
        self.assertEqual(s2i.calls, ["track"])

    def test_a_track_shrinking_off_the_face_is_detected_afresh(self):
        s2i = self.S2I(tracked=77.0, detected=410.0)
        got = self.crop(s2i)
        self.assertEqual((got[2], got[3], got[4]), ("lmk 410", 410.0, True))
        self.assertEqual(s2i.calls, ["track", "detect"])

    def test_a_frame_with_no_face_to_find_has_none(self):
        self.assertIsNone(self.crop(self.S2I(tracked=40.0, detected=None)))

    def test_the_first_frame_is_detected(self):
        s2i = self.S2I(detected=420.0)
        got = self.crop(s2i, last=None, ref=None)
        self.assertEqual((got[3], got[4]), (420.0, True))
        self.assertEqual(s2i.calls, ["detect"])


class RegisterFacelessTest(unittest.TestCase):
    """register: frames named faceless (a motion effect's, whose face Ditto must never draw on) are
    not looked at: each repeats the frame before it as faceless, and the frame after is detected
    afresh."""

    class S2I(CropTrackTest.S2I):
        def _get_kp_info(self, bchw):
            return {"kp": len(self.calls)}

        def landmark478(self, img):
            return None

    def setUp(self):
        import types
        from unittest.mock import patch
        from avatars.ditto import stream
        self.stream = stream
        core = types.ModuleType("core.atomic_components.avatar_registrar")
        core.smooth_x_s_info_lst = lambda infos, smo_k: infos
        modules = {"core": types.ModuleType("core"), "core.atomic_components": types.ModuleType("core.atomic_components"),
                   "core.atomic_components.avatar_registrar": core}
        patcher = patch.dict(sys.modules, modules)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.s2i = self.S2I()
        self.sdk = types.SimpleNamespace(avatar_registrar=types.SimpleNamespace(source2info=self.s2i),
                                         default_kwargs={})

    def register(self, n, faceless):
        frames = [np.full((8, 8, 3), i, np.uint8) for i in range(n)]
        return self.stream.register(self.sdk, frames, {}, log=lambda s: None, faceless=faceless)

    def test_faceless_frames_are_not_looked_at(self):
        self.register(4, faceless={1, 2})
        self.assertEqual(self.s2i.calls, ["detect", "detect"])

    def test_a_faceless_frame_is_never_drawn_on_nor_closed(self):
        infos, crops = self.register(4, faceless={1, 2})
        self.assertEqual([d.get("no_face", False) for d in infos], [False, True, True, False])
        self.assertEqual([d["mouth_open"] for d in infos[1:3]], [0.0, 0.0])
        self.assertTrue((crops[1] == crops[0]).all())

    def test_the_first_frame_cannot_be_faceless(self):
        with self.assertRaises(ValueError):
            self.register(3, faceless={0})

    def test_a_first_frame_with_no_face_found_is_a_no_face_error(self):
        self.s2i.detected = None  # a cat host: the detector finds no human face
        with self.assertRaises(self.stream.NoFaceError):
            self.register(3, faceless=set())


class LipAnchorTest(unittest.TestCase):
    """Ditto drives the lips relative to the source frame, so silence shows the source's mouth:
    the anchor moves the source lips to a closed reference frame's (task #216)."""

    def setUp(self):
        from avatars.ditto import stream
        self.stream = stream
        rng = np.random.default_rng(0)
        self.src = rng.normal(size=(1, 63)).astype(np.float32)
        self.ref = rng.normal(size=(1, 63)).astype(np.float32)

    def test_lip_keypoints_move_to_the_reference(self):
        delta = self.stream.lip_anchor_delta(self.src, self.ref, 1.0)
        lip = np.zeros((21, 3), bool)
        lip[self.stream.LIP_KEYPOINTS] = True
        lip = lip.reshape(1, -1)
        np.testing.assert_allclose((self.src + delta)[lip], self.ref[lip], rtol=1e-6)

    def test_other_keypoints_keep_the_source(self):
        delta = self.stream.lip_anchor_delta(self.src, self.ref, 1.0)
        lip = np.zeros((21, 3), bool)
        lip[self.stream.LIP_KEYPOINTS] = True
        self.assertFalse(np.any(delta[~lip.reshape(1, -1)]))

    def test_strength_zero_changes_nothing(self):
        self.assertFalse(np.any(self.stream.lip_anchor_delta(self.src, self.ref, 0.0)))

    def test_partial_strength_moves_part_way(self):
        half = self.stream.lip_anchor_delta(self.src, self.ref, 0.5)
        full = self.stream.lip_anchor_delta(self.src, self.ref, 1.0)
        np.testing.assert_allclose(half * 2, full, rtol=1e-6)


class CloseMouthWeightTest(unittest.TestCase):
    """Registration re-renders a source frame with closed lips by how far its lips are from the
    reference's: closed frames stay as they are, open ones are replaced fully (task #216)."""

    def setUp(self):
        from avatars.ditto import stream
        self.weight = stream.close_mouth_weight

    def test_a_closed_source_is_kept(self):
        self.assertEqual(self.weight(0.002), 0.0)

    def test_an_open_source_is_replaced(self):
        self.assertEqual(self.weight(0.0124), 1.0)

    def test_weight_grows_with_the_lip_distance(self):
        self.assertLess(self.weight(0.003), self.weight(0.005))

    def test_lip_distance_ignores_other_keypoints(self):
        from avatars.ditto import stream
        ref = np.zeros((1, 63), np.float32)
        exp = np.ones((21, 3), np.float32)
        exp[stream.LIP_KEYPOINTS] = 0
        self.assertEqual(stream.lip_distance(exp.reshape(1, -1), ref), 0.0)


class MouthOpeningTest(unittest.TestCase):
    """A source frame is re-rendered with closed lips only when the image shows an open mouth: a
    lowered head's closed lips measure far from the frontal reference and were pulled onto the chin."""

    def setUp(self):
        from avatars.ditto import stream
        self.stream = stream
        self.ref = np.zeros((1, 63), np.float32)
        self.far = np.zeros((21, 3), np.float32)
        self.far[stream.LIP_KEYPOINTS] = 0.01  # lip distance well past CLOSE_FULL
        self.far = self.far.reshape(1, -1)

    def landmarks(self, gap, width=100.0):
        p = np.zeros((478, 3), np.float32)
        p[78, 0], p[308, 0] = 0, width
        p[13, 1], p[14, 1] = 0, gap
        return p

    def test_opening_is_the_inner_lip_gap_over_the_mouth_width(self):
        self.assertAlmostEqual(self.stream.mouth_opening(self.landmarks(5.0)), 0.05)

    def test_a_closed_mouth_far_from_the_reference_is_kept(self):
        info = {"x_s_info": {"exp": self.far}, "mouth_open": 0.03}  # a lowered head, lips closed
        self.assertEqual(self.stream.source_close_weight(info, self.ref), 0.0)

    def test_an_open_mouth_far_from_the_reference_is_closed(self):
        info = {"x_s_info": {"exp": self.far}, "mouth_open": 0.1}
        self.assertEqual(self.stream.source_close_weight(info, self.ref), 1.0)

    def test_a_crop_without_a_face_is_unmeasured(self):
        def landmark478(img):  # Ditto's wrapper: reshapes None when MediaPipe finds no face
            return None.reshape(1, -1, 3)
        self.assertIsNone(self.stream.measure_mouth_open(landmark478, np.zeros((8, 8, 3), np.uint8)))

    def test_a_face_is_measured(self):
        lmk = self.landmarks(8.0)
        self.assertAlmostEqual(self.stream.measure_mouth_open(lambda img: lmk, None), 0.08)

    def test_an_old_registration_must_be_redone(self):
        with self.assertRaises(ValueError):
            self.stream.source_close_weight({"x_s_info": {"exp": self.far}}, self.ref)

    def pose_info(self, opening, pitch=5.0, yaw=0.0, roll=0.0, **extra):
        def logits(deg):
            v = np.full((1, 66), -50.0, np.float32)
            idx = int(round((deg + 97.5) / 3.0))
            v[0, np.clip(idx, 0, 65)] = 50.0
            return v
        return {"x_s_info": {"exp": self.far, "pitch": logits(pitch), "yaw": logits(yaw), "roll": logits(roll)},
                "mouth_open": opening, **extra}

    def test_frontal_parted_lips_are_closed_while_lowered_head_stays_untouched(self):
        ref_pose = np.array([6.0, 0.0, 0.0], np.float32)
        frontal_parted = self.pose_info(0.045, pitch=6.0)
        frontal_closed = self.pose_info(0.025, pitch=6.0)
        lowered_closed = self.pose_info(0.045, pitch=36.0)
        self.assertGreater(self.stream.source_close_weight(frontal_parted, self.ref, ref_pose), 0.5)
        self.assertEqual(self.stream.source_close_weight(frontal_closed, self.ref, ref_pose), 0.0)
        self.assertEqual(self.stream.source_close_weight(lowered_closed, self.ref, ref_pose), 0.0)

    def test_choose_lip_ref_frame_keeps_frame_zero_when_already_closed(self):
        infos = [self.pose_info(0.018, pitch=11.0), self.pose_info(0.001, pitch=11.0)]
        self.assertEqual(self.stream.choose_lip_ref_frame(infos), 0)

    def test_choose_lip_ref_frame_picks_closest_pose_closed_frame_when_frame_zero_is_parted(self):
        infos = [
            self.pose_info(0.042, pitch=6.0, yaw=-3.0),               # 0: base portrait parted lips
            self.pose_info(0.0, pitch=6.0, yaw=-3.0, unmeasured=True),  # 1: unmeasured must be skipped
            self.pose_info(0.0002, pitch=12.0, yaw=-3.0),             # 2: closed, tilted 6 deg
            self.pose_info(0.0008, pitch=6.0, yaw=-3.0),              # 3: closed, matches frame 0 pose
            self.pose_info(0.0001, pitch=6.0, yaw=-3.0, no_face=True),  # 4: faceless must be skipped
        ]
        self.assertEqual(self.stream.choose_lip_ref_frame(infos), 3)
        infos[0]["lip_ref_frame"] = 2
        self.assertEqual(self.stream.choose_lip_ref_frame(infos), 2)

    def test_choose_lip_ref_frame_prefers_natural_jaw_over_pursed_smirk(self):
        f0 = self.pose_info(0.042, pitch=6.0)
        smirk = self.pose_info(0.002, pitch=6.0)
        smirk["x_s_info"]["exp"] = self.far * 2.5  # raised chin / smirk far from frame 0's jaw
        natural = self.pose_info(0.008, pitch=6.0)
        natural["x_s_info"]["exp"] = self.far * 1.1  # closed lips at frame 0's resting jaw height
        self.assertEqual(self.stream.choose_lip_ref_frame([f0, smirk, natural]), 2)

    def test_smooth_weights_stays_within_clip_runs_and_removes_single_frame_drops(self):
        infos = [{}, {}, {"no_face": True}, {}, {}]
        runs = self.stream.face_runs(infos, segments=[(0, 3), (3, 5)])
        self.assertEqual(runs, [(0, 2), (3, 5)])
        sm = self.stream.smooth_weights([1.0, 0.0, 1.0, 0.0, 0.0], [(0, 3), (3, 5)], k=5)
        self.assertGreater(sm[1], 0.6)
        self.assertEqual(sm[3], 0.0)


class DetailTest(unittest.TestCase):
    """The pasted area gets the frame's fine detail back where the render agrees with it."""

    def setUp(self):
        rng = np.random.default_rng(1)
        self.back = np.clip(128 + rng.normal(0, 12, (120, 160, 3)), 0, 255).astype(np.uint8)  # textured skin

    def test_where_the_render_agrees_the_frame_detail_comes_back(self):
        import cv2
        soft = cv2.GaussianBlur(self.back, (0, 0), 2)  # what Ditto gives: the same skin, softened
        out = paste.restore_detail(soft, self.back)
        self.assertLess(np.abs(out - self.back.astype(np.float32)).mean(), 2.0)

    def test_where_the_render_differs_it_is_kept(self):
        render = np.full_like(self.back, 30)  # e.g. an open mouth where the frame has skin
        out = paste.restore_detail(render, self.back)
        self.assertLess(np.abs(out[40:80, 60:100] - 30).mean(), 2.0)

    def test_plain_paste_is_still_available(self):
        frame = np.full((700, 600, 3), 60, np.uint8)
        render = np.full((512, 512, 3), 200, np.uint8)
        m = np.array([[1, 0, 100], [0, 1, 50]], np.float32)
        out = paste.paste_lower(frame, render, m, detail=False)
        self.assertEqual(out[445, 390].tolist(), [200, 200, 200])


class WorkerTest(unittest.TestCase):
    """The real worker on the GPU (~10 s to start)."""

    def test_frames_come_after_the_delay(self):
        from avatars.ditto.client import DittoClient
        client = DittoClient(str(AVATAR))
        try:
            got = []
            for _ in range(6):  # 60 frames of silence, asking for frames 24 behind
                got += client.step(np.zeros(6400, np.float32), list(range(10)), 24)
        finally:
            client.close()
        first = got[24]
        self.assertIsNone(got[0])  # stream frame -24
        self.assertEqual(first[0].shape, (2, 3))
        self.assertEqual(first[1].shape, (512, 512, 3))


if __name__ == "__main__":
    unittest.main()

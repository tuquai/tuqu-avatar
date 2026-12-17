import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))

import ditto_register  # noqa: E402


class FacelessFramesTest(unittest.TestCase):
    """The frames of a motion effect (layout.json "lip_sync": false) are registered without a face."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.path = Path(self.tmp.name)

    def test_an_effect_clips_frames_are_faceless(self):
        (self.path / "layout.json").write_text(json.dumps([
            {"name": "neutral_1", "emotion": "neutral", "start": 0, "end": 3},
            {"name": "fx_abcdef_1", "emotion": "fx_abcdef", "start": 3, "end": 5, "lip_sync": False},
            {"name": "wave_1", "emotion": "wave", "start": 5, "end": 7, "lip_sync": True},
        ]))
        self.assertEqual(ditto_register.faceless_frames(self.path), {3, 4})
        self.assertEqual(ditto_register.clip_segments(self.path), [(0, 3), (3, 5), (5, 7)])

    def test_an_avatar_without_a_layout_has_none(self):
        self.assertEqual(ditto_register.faceless_frames(self.path), set())
        self.assertIsNone(ditto_register.clip_segments(self.path))

    def test_lazy_frames_streams_one_by_one_and_skips_faceless_decodes(self):
        import cv2
        import numpy as np

        imgs = self.path / "full_imgs"
        imgs.mkdir()
        files = []
        for idx, bgr in enumerate([(10, 20, 30), (40, 50, 60), (70, 80, 90)]):
            f = imgs / f"{idx:08d}.png"
            cv2.imwrite(str(f), np.full((4, 4, 3), bgr, dtype=np.uint8))
            files.append(str(f))
        # Overwrite faceless frame 1 with invalid bytes to prove it is never decoded
        Path(files[1]).write_bytes(b"not an image")

        lazy = ditto_register.LazyFrames(files, faceless={1})
        self.assertEqual(len(lazy), 3)
        frames = list(lazy)
        self.assertEqual(frames[0][0, 0].tolist(), [30, 20, 10])  # BGR -> RGB
        self.assertIsNone(frames[1])
        self.assertEqual(frames[2][0, 0].tolist(), [90, 80, 70])


class NoFaceExitTest(unittest.TestCase):
    """A first frame with no face ends the run with NO_FACE_EXIT, which the importer explains."""

    def test_no_face_exits_with_its_own_code(self):
        from unittest.mock import patch
        no_face = ditto_register.stream.NoFaceError("no face in frame 0")
        with patch.object(ditto_register, "main", side_effect=no_face), patch("sys.stderr"):
            with self.assertRaises(SystemExit) as caught:
                ditto_register.cli(["tuqu_cat"])
        self.assertEqual(caught.exception.code, ditto_register.NO_FACE_EXIT)


if __name__ == "__main__":
    unittest.main()

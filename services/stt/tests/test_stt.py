"""Speech to text: what comes out for the viewer page, and what is refused.

Run: python -m unittest discover tests  (from services/stt, in its environment; ffmpeg on the PATH)
The models are replaced by fakes, so no weights are needed.
"""
import os
import subprocess
import tempfile
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import requests
from fastapi.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import app as server  # noqa: E402


def recording():
    """Half a second of tone, as a browser's MediaRecorder would upload it."""
    return subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=300:duration=0.5",
                           "-c:a", "libopus", "-f", "webm", "-"], capture_output=True, check=True).stdout


class FakeModel:
    def __init__(self, result):
        self.result = result

    def generate(self, **_):
        return self.result


SPEECH = [{"key": "in", "value": [[30, 480]]}]
SILENCE = [{"key": "in", "value": []}]


class Case(unittest.TestCase):
    """SenseVoice only, with speech in every recording, unless a test says otherwise."""
    def setUp(self):
        for p in (patch.object(server, "model", FakeModel([{"text": "<|zh|><|NEUTRAL|><|Speech|><|withitn|>你好。"}])),
                  patch.object(server, "vad", FakeModel(SPEECH)),
                  patch.object(server, "QWEN_URL", "")):
            p.start()
            self.addCleanup(p.stop)
        self.client = TestClient(server.app)

    def post(self, body=None, content_type="audio/webm", **params):
        return self.client.post("/transcribe", content=recording() if body is None else body, params=params,
                                headers={"Content-Type": content_type})

    def text(self, **params):
        return self.post(**params).json()["text"]


class CachedTest(unittest.TestCase):
    def test_a_downloaded_model_is_loaded_from_its_folder(self):
        with tempfile.TemporaryDirectory() as models, patch.object(server, "MODELS", models):
            os.makedirs(os.path.join(models, server.VAD))
            self.assertEqual(server.cached(server.VAD), os.path.join(models, server.VAD))

    def test_a_model_not_downloaded_yet_is_named(self):
        with tempfile.TemporaryDirectory() as models, patch.object(server, "MODELS", models):
            self.assertEqual(server.cached(server.SENSEVOICE), server.SENSEVOICE)


class CleanTest(unittest.TestCase):
    def test_the_model_tags_are_taken_off(self):
        self.assertEqual(server.clean("<|zh|><|HAPPY|><|Speech|><|withitn|>你好呀。"), "你好呀。")

    def test_only_tags_is_nothing_said(self):
        self.assertEqual(server.clean("<|nospeech|><|Event_UNK|>"), "")

    def test_only_punctuation_is_nothing_said(self):
        self.assertEqual(server.clean("<|zh|><|NEUTRAL|>。"), "")


class NothingSaidTest(Case):
    def test_silence_is_nothing_said(self):
        server.vad = FakeModel(SILENCE)
        self.assertEqual(self.text(), "")

    def test_no_vad_result_is_nothing_said(self):
        server.vad = FakeModel([])
        self.assertEqual(self.text(), "")

    def test_no_speech_found_is_nothing_said(self):
        server.model = FakeModel([{"text": ""}])
        self.assertEqual(self.text(), "")

    def test_no_result_is_nothing_said(self):
        server.model = FakeModel([])
        self.assertEqual(self.text(), "")


class TranscribeTest(Case):
    def test_a_browser_recording_is_transcribed(self):
        self.assertEqual(self.post(content_type="audio/webm;codecs=opus").json(), {"text": "你好。"})

    def test_an_automatic_conversation_clip_is_transcribed(self):
        """The viewer page's voice detector uploads 16-bit PCM WAV (LiveTalking/web/vad/segments.mjs)."""
        wav = subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=300:duration=0.5",
                              "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", "-f", "wav", "-"],
                             capture_output=True, check=True).stdout
        self.assertEqual(self.post(wav, content_type="audio/wav").json(), {"text": "你好。"})

    def test_an_unknown_type_is_refused(self):
        self.assertEqual(self.post(content_type="application/x-mpegurl").status_code, 415)

    def test_something_that_is_not_audio_is_refused(self):
        self.assertEqual(self.post(b"not audio").status_code, 400)


class QwenTest(Case):
    def setUp(self):
        super().setUp()
        server.QWEN_URL = "http://qwen"
        p = patch.object(server, "qwen", Mock(return_value="蒂法，伸个懒腰吧。"))
        self.qwen = p.start()
        self.addCleanup(p.stop)

    def test_qwen_gives_the_words(self):
        self.assertEqual(self.text(), "蒂法，伸个懒腰吧。")

    def test_the_context_reaches_qwen(self):
        self.text(context="主播 Tifa。来自米德加")
        self.assertEqual(self.qwen.call_args.args[1], "主播 Tifa。来自米德加")

    def test_a_long_context_is_cut(self):
        self.text(context="字" * (server.MAX_CONTEXT + 50))
        self.assertEqual(len(self.qwen.call_args.args[1]), server.MAX_CONTEXT)

    def test_silence_never_reaches_qwen(self):
        server.vad = FakeModel(SILENCE)
        self.text()
        self.qwen.assert_not_called()

    def test_sensevoice_answers_when_qwen_is_down(self):
        self.qwen.side_effect = requests.ConnectionError("refused")
        self.assertEqual(self.text(), "你好。")

    def test_sensevoice_answers_when_qwen_is_slow(self):
        self.qwen.side_effect = requests.Timeout("5 s")
        self.assertEqual(self.text(), "你好。")

    def test_punctuation_from_qwen_is_nothing_said(self):
        self.qwen.return_value = "。"
        self.assertEqual(self.text(), "")


class QwenRequestTest(unittest.TestCase):
    """What is sent to the Qwen3-ASR service."""
    def posted(self):
        answer = Mock(json=Mock(return_value={"text": "神罗", "language": "Chinese"}))
        with patch.object(server, "QWEN_URL", "http://qwen"), \
                patch.object(server.requests, "post", Mock(return_value=answer)) as post, \
                patch("builtins.open", unittest.mock.mock_open(read_data=b"wav")):
            self.assertEqual(server.qwen("/tmp/in.wav", "神罗公司"), "神罗")
        return post

    def test_it_is_told_the_speech_is_chinese(self):
        self.assertEqual(self.posted().call_args.kwargs["data"]["language"], "Chinese")

    def test_the_wav_and_the_context_are_posted(self):
        post = self.posted()
        self.assertEqual((post.call_args.args[0], post.call_args.kwargs["data"]["context"],
                          post.call_args.kwargs["files"]["file"][0]), ("http://qwen/transcribe", "神罗公司", "in.wav"))

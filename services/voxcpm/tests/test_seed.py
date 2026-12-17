"""Seed control: the same seed gives the same audio, and every response says which seed it used.

Run: venv/bin/python -m unittest discover tests
The model is replaced by a fake whose output is torch noise, so no GPU or weights are needed.
"""
import asyncio
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

import numpy as np
import torch
from fastapi.testclient import TestClient

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import app as server  # noqa: E402


class SpeechEdgesTest(unittest.TestCase):
    def test_only_generated_edge_silence_is_shortened(self):
        quiet = np.zeros(160, dtype=np.float32)
        word = np.ones(160, dtype=np.float32)
        patches = [quiet, quiet, word, quiet, quiet, word, quiet, quiet]
        audio = np.concatenate(list(server._trim_edges(patches, 1000)))
        np.testing.assert_array_equal(audio, np.concatenate([quiet[:80], word, quiet, quiet, word, quiet]))

    def test_voice_is_forwarded_without_waiting_for_the_next_patch(self):
        def patches():
            yield np.ones(160)
            self.fail("waited for the next patch")
        self.assertEqual(len(next(server._trim_edges(patches(), 1000))), 160)


class ModelQueueTest(unittest.IsolatedAsyncioTestCase):
    async def test_a_second_stream_waits_for_the_last_patch(self):
        events = []
        started = asyncio.Event()
        finish = asyncio.Event()

        async def stream(scope, receive, send):
            events.append(scope["id"])
            started.set()
            await finish.wait()
            events.append("end")

        queue = server.ModelQueue(stream)
        scope = {"type": "http", "method": "POST"}
        first = asyncio.create_task(queue(dict(scope, id=1), None, None))
        await started.wait()
        second = asyncio.create_task(queue(dict(scope, id=2), None, None))
        await asyncio.sleep(0)
        finish.set()
        await asyncio.gather(first, second)
        self.assertEqual(events, [1, "end", 2, "end"])


class FakeTTSModel:
    sample_rate = 16000

    def __init__(self):
        self.caches = []  # prompt caches it was given, in order
        self.texts = []  # target texts it was given, in order
        self.references = []  # (audio, prompt_text) of the voices it encoded

    def build_prompt_cache(self, reference_wav_path, prompt_text=None, prompt_wav_path=None):
        import soundfile as sf
        self.references.append((sf.read(reference_wav_path, dtype="float32")[0], prompt_text))
        return {"mode": "ref_continuation"}

    def generate_with_prompt_cache(self, target_text, prompt_cache, cfg_value, inference_timesteps):
        self.caches.append(prompt_cache)
        self.texts.append(target_text)
        feat = torch.randn(4, 8)
        return torch.randn(1, 1600), None, feat

    def generate_with_prompt_cache_streaming(self, target_text, prompt_cache, cfg_value, inference_timesteps):
        """Like voxcpm: one decoded patch per step, plus the growing list of [1, 1, p, d] features."""
        self.caches.append(prompt_cache)
        self.texts.append(target_text)
        feats = [torch.randn(1, 1, 2, 4) for _ in range(2)]  # prompt context patches
        for _ in range(3):
            feats.append(torch.randn(1, 1, 2, 4))
            yield torch.randn(1, 160), None, feats


class FakeVoxCPM:
    tts_model = FakeTTSModel()

    def generate(self, text, **kw):
        return torch.randn(1600).numpy()

    def generate_streaming(self, text, **kw):
        for _ in range(3):
            yield torch.randn(800).numpy()


class FakeMgr:
    def __init__(self):
        self.voxcpm = FakeVoxCPM()
        self.voxcpm.tts_model = FakeTTSModel()
    sample_rate = 16000


class ServerTest(unittest.TestCase):
    def setUp(self):
        self.addCleanup(setattr, server, "_load_prompt_cache", server._load_prompt_cache)
        self._orig = server.get_mgr
        self.mgr = FakeMgr()
        server.get_mgr = lambda: self.mgr
        server._load_prompt_cache = lambda voice_id: {"mode": "continuation"}
        self.client = TestClient(server.app)

    def tearDown(self):
        server.get_mgr = self._orig

    def post(self, path, **data):
        r = self.client.post(path, data=data)
        self.assertEqual(r.status_code, 200, r.text)
        return r



class SeedTest(ServerTest):
    def test_same_seed_same_audio_design_stream(self):
        a = self.post("/api/voice-design/stream", text="你好", seed="42")
        torch.randn(100)  # disturb the global RNG in between
        b = self.post("/api/voice-design/stream", text="你好", seed="42")
        self.assertEqual(a.content, b.content)
        self.assertEqual(a.headers["X-Seed"], "42")

    def test_same_seed_same_audio_clone_stream(self):
        a = self.post("/api/voice-clone/stream", target_text="你好", voice_id="v", seed="7")
        b = self.post("/api/voice-clone/stream", target_text="你好", voice_id="v", seed="7")
        self.assertEqual(a.content, b.content)

    def test_same_seed_same_audio_non_streaming(self):
        a = self.post("/api/voice-design", text="你好", seed="3")
        b = self.post("/api/voice-design", text="你好", seed="3")
        self.assertEqual(a.content, b.content)
        c = self.post("/api/voice-clone", target_text="你好", voice_id="v", seed="3")
        d = self.post("/api/voice-clone", target_text="你好", voice_id="v", seed="3")
        self.assertEqual(c.content, d.content)

    def test_no_seed_picks_one_and_reports_it(self):
        a = self.post("/api/voice-design/stream", text="你好")
        seed = int(a.headers["X-Seed"])
        self.assertGreaterEqual(seed, 0)
        b = self.post("/api/voice-design/stream", text="你好", seed=str(seed))
        self.assertEqual(a.content, b.content)

    def test_different_seeds_differ(self):
        a = self.post("/api/voice-design/stream", text="你好", seed="1")
        b = self.post("/api/voice-design/stream", text="你好", seed="2")
        self.assertNotEqual(a.content, b.content)


class CloneStreamingTest(ServerTest):
    """/api/voice-clone/stream streams each sentence patch by patch (first audio after ~0.2 s, not
    after the whole sentence); the next sentence continues from the whole previous one."""

    def test_clone_audio_arrives_in_patches(self):
        r = self.post("/api/voice-clone/stream", target_text="你好。", voice_id="v", seed="1")
        self.assertEqual(len(r.content) - 44, 3 * 160 * 2)  # three 160-sample patches, int16

    def test_next_sentence_continues_from_the_whole_previous_one(self):
        long = "第一句" + "很长" * 30 + "。第二句" + "也很长" * 20 + "。"  # over CHUNK_MAX_CHARS: two chunks
        self.post("/api/voice-clone/stream", target_text=long, voice_id="v")
        caches = self.mgr.voxcpm.tts_model.caches
        self.assertEqual(len(caches), 2)
        self.assertEqual(tuple(caches[1]["audio_feat"].shape), (5, 2, 4))  # context + 3 new patches

    def test_speed_change_needs_the_whole_sentence(self):
        r = self.post("/api/voice-clone/stream", target_text="你好。", voice_id="v", speed="1.3")
        self.assertNotEqual(len(r.content) - 44, 3 * 160 * 2)


class StyleTest(ServerTest):
    """VoxCPM2 follows "(style)text" only when cloning from reference audio alone; continuing from a
    saved voice's reference text it reads the instruction aloud (measured: the ASR heard "开心地，…").
    So a styled sentence clones from the voice's reference features only, every chunk styled."""

    REF = torch.randn(3, 4)

    def setUp(self):
        super().setUp()
        server._load_prompt_cache = lambda voice_id: {
            "mode": "ref_continuation", "ref_audio_feat": self.REF, "prompt_text": "参考台词", "audio_feat": torch.randn(5, 4)}

    def model(self):
        return self.mgr.voxcpm.tts_model

    def test_a_styled_sentence_clones_from_the_reference_alone(self):
        self.post("/api/voice-clone/stream", target_text="你好。", voice_id="v", style_prompt="开心地")
        self.assertEqual(self.model().texts, ["(开心地)你好。"])
        cache = self.model().caches[0]
        self.assertEqual(cache["mode"], "reference")
        self.assertIs(cache["ref_audio_feat"], self.REF)
        self.assertNotIn("prompt_text", cache)

    def test_every_chunk_of_a_long_styled_text_is_styled_and_none_continues(self):
        long = "第一句" + "很长" * 30 + "。第二句" + "也很长" * 20 + "。"
        self.post("/api/voice-clone", target_text=long, voice_id="v", style_prompt="委屈地")
        self.assertEqual(len(self.model().texts), 2)
        self.assertTrue(all(t.startswith("(委屈地)") for t in self.model().texts), self.model().texts)
        self.assertEqual([c["mode"] for c in self.model().caches], ["reference", "reference"])

    def test_without_a_style_the_saved_voice_is_continued_as_before(self):
        self.post("/api/voice-clone/stream", target_text="你好。", voice_id="v")
        self.assertEqual((self.model().texts, self.model().caches[0]["mode"]), (["你好。"], "ref_continuation"))

    def test_avatar_keeps_reference_instead_of_switching_speakers_for_a_mood(self):
        with patch.dict(server.os.environ, VOXCPM_STABLE_VOICE="1"):
            for endpoint in ("/api/voice-clone", "/api/voice-clone/stream"):
                self.post(endpoint, target_text="你好。", voice_id="v", style_prompt="开心地")
        self.assertEqual(self.model().texts, ["你好。", "你好。"])
        self.assertTrue(all(c["mode"] == "ref_continuation" for c in self.model().caches))

    def test_old_voice_reuses_its_own_features_and_transcript(self):
        import tempfile
        ref = torch.randn(5, 4, 64)
        with tempfile.TemporaryDirectory() as folder, patch.object(server, "VOICES_DIR", Path(folder)):
            (Path(folder) / "v").mkdir()
            with patch.object(server, "_transcribe_features", return_value="参考台词") as transcribe:
                for _ in range(2):
                    cache = server._anchor_voice(self.mgr, "v", {"mode": "reference", "ref_audio_feat": ref})
                    self.assertIs(cache["audio_feat"], ref)
                    self.assertEqual(cache["prompt_text"], "参考台词")
                transcribe.assert_called_once()


class DesignedVoiceTest(ServerTest):
    """Voice design draws a new speaker for every sentence, even with one seed (the seed only
    repeats the same sentence): /api/voices/from-design saves one designed sentence as a voice."""

    def setUp(self):
        super().setUp()
        import tempfile
        self.tmp = tempfile.TemporaryDirectory()
        self._voices = server.VOICES_DIR
        server.VOICES_DIR = Path(self.tmp.name)

    def tearDown(self):
        server.VOICES_DIR = self._voices
        self.tmp.cleanup()
        super().tearDown()

    def test_the_saved_voice_is_the_sentence_the_stream_spoke(self):
        heard = self.post("/api/voice-design/stream", text="大家好", description="年轻女性", seed="42").content
        meta = self.post("/api/voices/from-design", text="大家好", description="年轻女性", seed="42").json()
        audio, text = self.mgr.voxcpm.tts_model.references[-1]
        pcm = np.frombuffer(heard[44:], np.int16) / 32768
        self.assertEqual(len(audio), len(pcm))
        self.assertLessEqual(np.abs(audio - pcm).max(), 2 / 32768)  # two int16 roundings only
        self.assertEqual((text, meta["has_text"], meta["seed"], meta["description"]), ("大家好", True, 42, "年轻女性"))

    def test_it_is_listed_with_its_name(self):
        meta = self.post("/api/voices/from-design", text="大家好", seed="7", name="主播A").json()
        self.assertEqual([v["name"] for v in self.client.get("/api/voices").json()], ["主播A"])
        self.assertTrue((server.VOICES_DIR / meta["id"] / "meta.json").exists())

    def test_a_seed_is_required(self):
        r = self.client.post("/api/voices/from-design", data={"text": "大家好", "seed": "-1"})
        self.assertEqual(r.status_code, 400)


class LowRamLoaderTest(unittest.TestCase):
    """Streaming safetensors loader keeps AudioVAE in float32, casts LM weights/buffers to lm_dtype,
    skips redundant float32 CPU initialization, and restores global torch defaults afterward."""

    def test_streaming_from_local_preserves_vae_float32_and_loads_lm_bfloat16(self):
        import json
        import tempfile
        import types
        from safetensors.torch import save_file

        class TinyConfig:
            def __init__(self, d):
                self.device = d.get("device", "cpu")
                self.dtype = d.get("dtype", "bfloat16")
                self.audio_vae_config = None

            @classmethod
            def model_validate_json(cls, raw):
                return cls(json.loads(raw))

        class TinyTokenizer:
            @classmethod
            def from_pretrained(cls, path):
                return cls()

        class TinyVAE(torch.nn.Module):
            def __init__(self, config=None):
                super().__init__()
                self.conv = torch.nn.Linear(4, 4, bias=False)

        class TinyVox(torch.nn.Module):
            def __init__(self, config, tokenizer, audio_vae, lora_config=None):
                super().__init__()
                self.config = config
                self.device = "cpu"
                self.proj = torch.nn.Linear(4, 4, bias=False)
                self.register_buffer("rope", torch.arange(4, dtype=torch.float32))
                self.audio_vae = audio_vae

            def optimize(self, disable=False):
                return self

            @classmethod
            def from_local(cls, path, optimize=True, training=False, lora_config=None):
                raise AssertionError("fallback from_local should not be called")

        fake_mod = types.ModuleType("_fake_voxcpm_mod")
        fake_mod.VoxCPMConfig = TinyConfig
        fake_mod.LlamaTokenizerFast = TinyTokenizer
        fake_mod.AudioVAEV2 = TinyVAE
        fake_mod.get_dtype = lambda dt: torch.bfloat16 if dt == "bfloat16" else torch.float32
        TinyVox.__module__ = "_fake_voxcpm_mod"
        sys.modules["_fake_voxcpm_mod"] = fake_mod
        self.addCleanup(sys.modules.pop, "_fake_voxcpm_mod", None)

        TinyVox.from_local = server._make_streaming_from_local(TinyVox.__dict__["from_local"], "AudioVAEV2")

        vae_w = torch.tensor([[1.1234567, -2.2345678, 3.3456789, -4.4567891]] * 4, dtype=torch.float32)
        lm_w = torch.full((4, 4), 2.5, dtype=torch.bfloat16)
        orig_reset = torch.nn.Linear.reset_parameters

        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "config.json").write_text(json.dumps({"device": "cpu", "dtype": "bfloat16"}))
            torch.save({"state_dict": {"conv.weight": vae_w}}, Path(tmp, "audiovae.pth"))
            save_file({"proj.weight": lm_w}, str(Path(tmp, "model.safetensors")))
            model = TinyVox.from_local(tmp, optimize=False)

        self.assertIs(torch.get_default_dtype(), torch.float32)
        self.assertIs(torch.nn.Linear.reset_parameters, orig_reset)
        self.assertEqual(model.audio_vae.conv.weight.dtype, torch.float32)
        torch.testing.assert_close(model.audio_vae.conv.weight, vae_w, rtol=0, atol=0)
        self.assertEqual(model.proj.weight.dtype, torch.bfloat16)
        torch.testing.assert_close(model.proj.weight, lm_w)
        self.assertEqual(model.rope.dtype, torch.bfloat16)


if __name__ == "__main__":
    unittest.main()

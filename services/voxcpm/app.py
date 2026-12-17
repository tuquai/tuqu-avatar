import asyncio
import os
import re
import sys

os.environ["TOKENIZERS_PARALLELISM"] = "false"

import json
import logging
import random
import tempfile
import time
import uuid
from pathlib import Path
from typing import Optional

import struct

# Loading the 4.7 GB checkpoint is mostly CPU-side conversion; torch's default (one thread per
# core, 32 here) made it peak at ~24 cores without getting faster. 8 threads load it in the same
# ~9.5 s and use less than half the CPU. VOXCPM_TORCH_THREADS=0 restores torch's default.
# Set the OpenMP pools before torch is imported; set_num_threads() below covers torch itself.
try:
    VOXCPM_TORCH_THREADS = int(os.environ.get("VOXCPM_TORCH_THREADS", "8"))
except ValueError:
    VOXCPM_TORCH_THREADS = 8
if VOXCPM_TORCH_THREADS > 0:
    os.environ.setdefault("OMP_NUM_THREADS", str(VOXCPM_TORCH_THREADS))
    os.environ.setdefault("MKL_NUM_THREADS", str(VOXCPM_TORCH_THREADS))

import librosa
import numpy as np
import soundfile as sf
import torch
from fastapi import FastAPI, File, Form, UploadFile, HTTPException
from fastapi.responses import FileResponse, HTMLResponse, JSONResponse, StreamingResponse
from fastapi.staticfiles import StaticFiles

if VOXCPM_TORCH_THREADS > 0:
    torch.set_num_threads(VOXCPM_TORCH_THREADS)

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s - %(levelname)s - %(message)s",
    handlers=[logging.StreamHandler(sys.stdout)],
)
logger = logging.getLogger(__name__)

app = FastAPI(title="VoxCPM Studio", version="1.0.0")


class ModelQueue:
    """VoxCPM has one shared KV cache. Keep it until the last streaming patch is sent."""
    def __init__(self, app):
        self.app = app
        self.lock = asyncio.Lock()

    async def __call__(self, scope, receive, send):
        if scope["type"] == "http" and scope["method"] == "POST":
            async with self.lock:
                await self.app(scope, receive, send)
        else:
            await self.app(scope, receive, send)


app.add_middleware(ModelQueue)

STATIC_DIR = Path(__file__).parent / "static"
OUTPUT_DIR = Path(tempfile.gettempdir()) / "voxcpm_outputs"
OUTPUT_DIR.mkdir(parents=True, exist_ok=True)
# saved voices (meta.json + prompt_cache.pt per voice); run.sh points it at data/voices of the repo
VOICES_DIR = Path(os.environ.get("VOXCPM_VOICES_DIR") or Path(__file__).parent / "saved_voices")
VOICES_DIR.mkdir(parents=True, exist_ok=True)

app.mount("/static", StaticFiles(directory=str(STATIC_DIR)), name="static")


_LOW_RAM_PATCHED = False

_SAFETENSORS_DTYPES = {
    "BF16": torch.bfloat16,
    "F16": torch.float16,
    "F32": torch.float32,
    "F64": torch.float64,
    "I64": torch.int64,
    "I32": torch.int32,
    "I16": torch.int16,
    "I8": torch.int8,
    "U8": torch.uint8,
    "BOOL": torch.bool,
}


def _drop_file_cache(fd: int, length: int = 0) -> None:
    if hasattr(os, "posix_fadvise") and hasattr(os, "POSIX_FADV_DONTNEED"):
        try:
            os.posix_fadvise(fd, 0, length, os.POSIX_FADV_DONTNEED)
        except OSError:
            pass


def _trim_process_heap() -> None:
    import ctypes
    import gc

    gc.collect()
    try:
        ctypes.CDLL("libc.so.6").malloc_trim(0)
    except Exception:
        pass


def _stream_safetensors_no_mmap(safetensors_path: str, targets: dict, sync_cuda: bool) -> set:
    """Stream tensors from a .safetensors file into *targets* via standard buffered file I/O.

    Avoids mmap() completely: on WSL2 (/dev/dxg), mapping a 4.3 GB safetensors file faults the whole
    file into VmHWM and passing mmap-backed pointers directly to cuMemcpyHtoD can crash the WSL2 VM
    with exit code 0x00000001 while accumulating gigabytes of D3D12 upload-heap staging buffers.
    """
    with open(safetensors_path, "rb") as sf_file:
        raw_len = sf_file.read(8)
        if len(raw_len) < 8:
            raise ValueError(f"Truncated safetensors header in {safetensors_path}")
        (header_len,) = struct.unpack("<Q", raw_len)
        if header_len == 0 or header_len > 100 * 1024 * 1024:
            raise ValueError(f"Invalid safetensors header size {header_len} in {safetensors_path}")
        header = json.loads(sf_file.read(header_len).decode("utf-8"))
        data_base = 8 + header_len

        entries = []
        max_nbytes = 1
        for key, info in header.items():
            if key == "__metadata__":
                continue
            dst = targets.get(key)
            if dst is None:
                continue
            src_dtype = _SAFETENSORS_DTYPES.get(info["dtype"])
            if src_dtype is None:
                raise ValueError(f"Unsupported safetensors dtype {info['dtype']} for {key}")
            start, end = info["data_offsets"]
            nbytes = end - start
            if nbytes > max_nbytes:
                max_nbytes = nbytes
            entries.append((start, end, key, src_dtype, info["shape"], dst))

        entries.sort(key=lambda item: item[0])
        buf = torch.empty(max_nbytes, dtype=torch.uint8)
        mv = memoryview(buf.numpy())
        loaded = set()
        bytes_since_sync = 0
        fd = sf_file.fileno()

        with torch.no_grad():
            for start, end, key, src_dtype, shape, dst in entries:
                nbytes = end - start
                if nbytes == 0:
                    dst.copy_(torch.empty(shape, dtype=src_dtype))
                    loaded.add(key)
                    continue
                sf_file.seek(data_base + start)
                view = mv[:nbytes]
                pos = 0
                while pos < nbytes:
                    n_read = sf_file.readinto(view[pos:])
                    if not n_read:
                        raise EOFError(f"Unexpected EOF reading {key} from {safetensors_path}")
                    pos += n_read
                src = buf[:nbytes].view(src_dtype).reshape(shape)
                dst.copy_(src, non_blocking=False)
                loaded.add(key)
                bytes_since_sync += nbytes
                if bytes_since_sync >= 64 * 1024 * 1024:
                    if sync_cuda:
                        torch.cuda.synchronize()
                    _drop_file_cache(fd, data_base + end)
                    bytes_since_sync = 0

        if sync_cuda:
            torch.cuda.synchronize()
        _drop_file_cache(fd, 0)
        del mv, buf
    return loaded


def _make_streaming_from_local(orig_from_local, vae_attr: str):
    """Build a low-RAM, mmap-free replacement for VoxCPM{,2}Model.from_local.

    Upstream from_local constructs the 2.15B-parameter model on CPU in float32 (8.6 GB) with random
    uniform initialization, casts a copy to bfloat16 (+4.3 GB = 12.9 GB dirty anonymous RAM), and
    mmaps/loads the full 4.3 GB safetensors dict before moving to CUDA. Even with safetensors
    safe_open(), mmap faults 4.3 GB into VmHWM and triggers WSL2 /dev/dxg crashes (0x00000001).

    Instead, load AudioVAE first, instantiate the model skeleton directly on the target device in
    lm_dtype without redundant random initialization, and stream model.safetensors via standard
    buffered file reads while dropping page cache and synchronizing CUDA staging buffers.
    Peak VmHWM drops from ~13.5 GB (or 5.8 GB with mmap) down to < 1.1 GB.
    """
    @classmethod
    def _from_local(cls, path: str, optimize: bool = True, training: bool = False, lora_config=None):
        safetensors_path = os.path.join(path, "model.safetensors")
        low_ram = os.environ.get("VOXCPM_LOW_RAM_LOAD", "1").strip().lower() not in (
            "0", "false", "no", "off"
        )
        if training or lora_config is not None or not low_ram or not os.path.exists(safetensors_path):
            return orig_from_local.__func__(
                cls, path, optimize=optimize, training=training, lora_config=lora_config
            )

        import importlib
        import torch.nn as nn

        mod = importlib.import_module(cls.__module__)
        with open(os.path.join(path, "config.json"), "r", encoding="utf-8") as cfg_f:
            config = mod.VoxCPMConfig.model_validate_json(cfg_f.read())
        # Chunking keeps every call under ~400 tokens (100 chars + <=75 prompt patches + <=120 output
        # patches); capping static KV cache from 8192 to 1536 saves ~600 MB VRAM and speeds up attention.
        try:
            max_kv = int(os.environ.get("VOXCPM_MAX_LENGTH", "1536"))
        except ValueError:
            max_kv = 1536
        if max_kv > 0 and hasattr(config, "max_length") and config.max_length > max_kv:
            config.max_length = max_kv

        target_device = config.device
        if not torch.cuda.is_available():
            target_device = "mps" if torch.backends.mps.is_available() else "cpu"
        is_cuda = target_device == "cuda" or str(target_device).startswith("cuda:")
        if not is_cuda and target_device != "cpu":
            return orig_from_local.__func__(
                cls, path, optimize=optimize, training=training, lora_config=lora_config
            )

        tokenizer = mod.LlamaTokenizerFast.from_pretrained(path)
        vae_cls = getattr(mod, vae_attr)
        audio_vae_config = getattr(config, "audio_vae_config", None)
        audio_vae = vae_cls(config=audio_vae_config) if audio_vae_config else vae_cls()

        audiovae_safetensors_path = os.path.join(path, "audiovae.safetensors")
        audiovae_pth_path = os.path.join(path, "audiovae.pth")
        if os.path.exists(audiovae_safetensors_path):
            print(f"Loading AudioVAE from safetensors: {audiovae_safetensors_path}", file=sys.stderr)
            vae_targets = dict(audio_vae.named_parameters())
            vae_targets.update(audio_vae.named_buffers())
            _stream_safetensors_no_mmap(audiovae_safetensors_path, vae_targets, sync_cuda=False)
            del vae_targets
        elif os.path.exists(audiovae_pth_path):
            print(f"Loading AudioVAE from pytorch: {audiovae_pth_path}", file=sys.stderr)
            with open(audiovae_pth_path, "rb") as vae_f:
                checkpoint = torch.load(vae_f, map_location="cpu", weights_only=True)
                _drop_file_cache(vae_f.fileno(), 0)
            vae_state_dict = checkpoint.get("state_dict", checkpoint)
            audio_vae.load_state_dict(vae_state_dict, strict=False)
            del vae_state_dict, checkpoint
        else:
            raise FileNotFoundError(
                f"AudioVAE checkpoint not found. Expected either {audiovae_safetensors_path} or {audiovae_pth_path}"
            )

        audio_vae = audio_vae.to(device=target_device, dtype=torch.float32)
        if is_cuda:
            torch.cuda.synchronize()
        _trim_process_heap()

        lm_dtype = mod.get_dtype(config.dtype)
        prev_dtype = torch.get_default_dtype()
        orig_linear_reset = nn.Linear.reset_parameters
        orig_embed_reset = nn.Embedding.reset_parameters
        try:
            torch.set_default_dtype(lm_dtype)
            nn.Linear.reset_parameters = lambda self: None
            nn.Embedding.reset_parameters = lambda self: None
            with torch.device(target_device):
                model = cls(config, tokenizer, audio_vae, lora_config)
        finally:
            nn.Linear.reset_parameters = orig_linear_reset
            nn.Embedding.reset_parameters = orig_embed_reset
            torch.set_default_dtype(prev_dtype)

        # Keep loaded float32 AudioVAE weights untouched while casting LM/RoPE buffers to lm_dtype.
        model._modules["audio_vae"] = None
        model = model.to(device=target_device, dtype=lm_dtype)
        model.audio_vae = audio_vae

        print(f"Streaming model weights from safetensors: {safetensors_path}", file=sys.stderr)
        targets = dict(model.named_parameters())
        targets.update(model.named_buffers())
        loaded = _stream_safetensors_no_mmap(safetensors_path, targets, sync_cuda=is_cuda)

        missing = [
            name for name, _ in model.named_parameters()
            if not name.startswith("audio_vae.") and name not in loaded
        ]
        if missing:
            logger.warning("VoxCPM checkpoint omitted %d parameters (zeroing): %s", len(missing), missing[:5])
            with torch.no_grad():
                for name in missing:
                    targets[name].zero_()

        del targets
        _trim_process_heap()
        if is_cuda:
            torch.cuda.empty_cache()
        return model.eval().optimize(disable=not optimize)

    return _from_local


def _install_low_ram_voxcpm_loader() -> None:
    global _LOW_RAM_PATCHED
    if _LOW_RAM_PATCHED:
        return
    from voxcpm.model.voxcpm import VoxCPMModel
    from voxcpm.model.voxcpm2 import VoxCPM2Model

    VoxCPM2Model.from_local = _make_streaming_from_local(VoxCPM2Model.__dict__["from_local"], "AudioVAEV2")
    VoxCPMModel.from_local = _make_streaming_from_local(VoxCPMModel.__dict__["from_local"], "AudioVAE")
    _LOW_RAM_PATCHED = True


def _resolve_hf_model(model_id: str) -> str:
    """Use the local HuggingFace snapshot directly when already cached so reloads never stall on
    huggingface.co metadata checks."""
    if os.path.isdir(model_id):
        return model_id
    try:
        from huggingface_hub import snapshot_download

        local = snapshot_download(repo_id=model_id, local_files_only=True)
        if os.path.isdir(local) and (
            os.path.exists(os.path.join(local, "model.safetensors"))
            or os.path.exists(os.path.join(local, "pytorch_model.bin"))
        ):
            return local
    except Exception:
        pass
    return model_id


def _resolve_ms_model(model_id: str) -> str:
    """Use the local ModelScope directory when already downloaded so funasr does not block querying
    modelscope.cn on every load."""
    root = os.path.join(
        os.environ.get("MODELSCOPE_CACHE", os.path.expanduser("~/.cache/modelscope/hub")),
        "models",
        model_id,
    )
    return root if os.path.isdir(root) else model_id


class ModelManager:
    """Lazy-loads the VoxCPM model and optional ASR model on first use."""

    def __init__(self, model_id: str = "openbmb/VoxCPM2"):
        self.model_id = model_id
        self.device = "cuda" if torch.cuda.is_available() else "cpu"
        self._voxcpm = None
        self._asr = None

    @property
    def voxcpm(self):
        if self._voxcpm is None:
            import voxcpm as vcpm

            _install_low_ram_voxcpm_loader()
            # The ZipEnhancer denoiser is only used by generate(denoise=True); nothing in this app
            # asks for it, but loading it costs ~10 s and a modelscope.cn round trip on first use.
            # VOXCPM_LOAD_DENOISER=1 restores the old unconditional load.
            load_denoiser = os.environ.get("VOXCPM_LOAD_DENOISER", "0").strip().lower() not in (
                "0", "false", "no", "off")
            resolved = _resolve_hf_model(self.model_id)
            logger.info("Loading VoxCPM model: %s (device=%s)", self.model_id, self.device)
            self._voxcpm = vcpm.VoxCPM.from_pretrained(
                resolved, optimize=False, load_denoiser=load_denoiser)
            logger.info("VoxCPM model loaded.")
        return self._voxcpm

    @property
    def asr(self):
        if self._asr is None:
            from funasr import AutoModel

            asr_path = _resolve_ms_model("iic/SenseVoiceSmall")
            logger.info("Loading ASR model: %s", asr_path)
            self._asr = AutoModel(
                model=asr_path,
                disable_update=True,
                log_level="WARNING",
                device="cuda:0" if self.device == "cuda" else "cpu",
            )
            _trim_process_heap()
            logger.info("ASR model loaded.")
        return self._asr

    @property
    def sample_rate(self) -> int:
        return self.voxcpm.tts_model.sample_rate

    def recognize(self, audio_path: str) -> str:
        stt_url = (os.environ.get("STT_URL") or "").strip().rstrip("/")
        if stt_url:
            try:
                import urllib.request

                with open(audio_path, "rb") as f:
                    wav_bytes = f.read()
                req = urllib.request.Request(
                    f"{stt_url}/transcribe",
                    data=wav_bytes,
                    headers={"Content-Type": "audio/wav"},
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=30) as resp:
                    payload = json.loads(resp.read().decode("utf-8"))
                    text = (payload.get("text") or "").strip()
                    if text:
                        return text
            except Exception as exc:
                logger.warning("STT service %s unavailable (%s), falling back to local ASR", stt_url, exc)
        res = self.asr.generate(input=audio_path, language="auto", use_itn=True)
        return res[0]["text"].split("|>")[-1]


mgr: Optional[ModelManager] = None


def get_mgr() -> ModelManager:
    global mgr
    if mgr is None:
        model_id = os.environ.get("VOXCPM_MODEL_ID", "openbmb/VoxCPM2")
        mgr = ModelManager(model_id=model_id)
    return mgr


def _pick_seed(seed: int) -> int:
    """Negative = random. The seed used goes back in the X-Seed header, so a good take can be repeated."""
    return seed if seed >= 0 else random.randrange(2**31)


def _seed_rng(seed: int) -> None:
    # The only sampling is the CFM noise (torch.randn); manual_seed also seeds every CUDA device.
    # Global RNG: two generations running at the same time make each other unreproducible.
    torch.manual_seed(seed)


def save_wav(wav: np.ndarray, sr: int) -> Path:
    fname = f"{uuid.uuid4().hex[:12]}.wav"
    out_path = OUTPUT_DIR / fname
    sf.write(str(out_path), wav, sr)
    return out_path


# ------------------------------------------------------------------ #
#  Long-text chunking: split → generate per-chunk → rolling cache
#  Prevents quality degradation (noise, speaker drift) on long text.
# ------------------------------------------------------------------ #

CHUNK_MAX_CHARS = 100
MAX_PROMPT_AUDIO_LEN = 75


def _apply_speed(wav: np.ndarray, speed: float) -> np.ndarray:
    """Time-stretch *wav* by *speed* factor (>1 = faster, <1 = slower).

    Uses librosa phase-vocoder so pitch is preserved.
    """
    if abs(speed - 1.0) < 0.02:
        return wav
    stretched = librosa.effects.time_stretch(wav.astype(np.float32), rate=speed)
    return stretched


def _pause_samples(text: str, pause_scale: float, sr: int) -> np.ndarray:
    """Return a silence array to append after *text* based on trailing punctuation.

    pause_scale = 1.0 → natural pauses (350 ms sentence-end / 130 ms clause).
    pause_scale = 0.0 → no added pauses.
    """
    if pause_scale < 0.02:
        return np.array([], dtype=np.float32)
    stripped = text.rstrip()
    last = stripped[-1] if stripped else ""
    if last in "。！？!?":
        ms = int(350 * pause_scale)
    elif last in "，、；：,.;:—":
        ms = int(130 * pause_scale)
    else:
        ms = int(60 * pause_scale)
    n = int(sr * ms / 1000)
    return np.zeros(n, dtype=np.float32) if n > 0 else np.array([], dtype=np.float32)


def split_text_into_chunks(text: str, max_chars: int = CHUNK_MAX_CHARS) -> list:
    """Split *text* at natural sentence / clause boundaries.

    Returns a list of non-empty strings, each at most *max_chars* long
    (best-effort; a single clause longer than *max_chars* is kept intact).
    """
    text = text.strip()
    if not text:
        return []
    if len(text) <= max_chars:
        return [text]

    parts = re.split(r"(?<=[。！？!?\n])", text)
    parts = [p for p in parts if p.strip()]

    merged: list = []
    buf = ""
    for p in parts:
        if buf and len(buf) + len(p) > max_chars:
            merged.append(buf)
            buf = p
        else:
            buf += p
    if buf:
        merged.append(buf)

    result: list = []
    for seg in merged:
        if len(seg) <= max_chars:
            result.append(seg)
            continue
        clauses = re.split(r"(?<=[，、；：,.;:—])", seg)
        clauses = [c for c in clauses if c.strip()]
        buf = ""
        for c in clauses:
            if buf and len(buf) + len(c) > max_chars:
                result.append(buf)
                buf = c
            else:
                buf += c
        if buf:
            result.append(buf)

    if len(result) > 1 and len(result[-1]) < 10:
        last = result.pop()
        result[-1] += last

    return result


def _build_prompt_cache_from_ref(m, ref_path: str, ref_text: str):
    """Build a reusable prompt_cache from an uploaded reference audio."""
    kwargs: dict = {"reference_wav_path": ref_path}
    if ref_text:
        kwargs["prompt_text"] = ref_text
        kwargs["prompt_wav_path"] = ref_path
    return m.voxcpm.tts_model.build_prompt_cache(**kwargs)


def _rolling_cache(original_ref, chunk_text: str, audio_feat: torch.Tensor) -> dict:
    """Create a bounded rolling cache: original ref identity + last chunk tail."""
    tail = min(audio_feat.shape[0], MAX_PROMPT_AUDIO_LEN)
    cache: dict = {
        "prompt_text": chunk_text,
        "audio_feat": audio_feat[-tail:],
    }
    if original_ref is not None:
        cache["ref_audio_feat"] = original_ref
        cache["mode"] = "ref_continuation"
    else:
        cache["mode"] = "continuation"
    return cache


def _style_cache(prompt_cache: dict) -> dict:
    """The cache a styled sentence is spoken from. VoxCPM2 follows a "(style)text" instruction only
    when cloning from reference audio alone (its CLI refuses --control with --prompt-text); continuing
    from a voice's reference text it reads the instruction aloud (measured: the ASR heard "开心地，…").
    So the voice's reference features only, without its reference text."""
    ref = (prompt_cache or {}).get("ref_audio_feat")
    if ref is None:
        raise HTTPException(400, "This voice has no reference audio features, so it cannot take a style_prompt.")
    return {"ref_audio_feat": ref, "mode": "reference"}


def _generate_chunked(
    m, target_text: str, prompt_cache: dict,
    cfg_value: float, inference_timesteps: int,
    pause_scale: float = 1.0, speed: float = 1.0, style: str = "",
) -> np.ndarray:
    """Generate audio for *target_text*, auto-chunking long text.

    pause_scale: silence multiplier between chunks (1.0 = natural pauses).
    speed: time-stretch factor (1.0 = original speed, 0.7 = 30% slower).
    style: "(style)" goes before every chunk, each spoken from prompt_cache as it is (a _style_cache):
    a continued chunk would read the instruction aloud.
    """
    chunks = split_text_into_chunks(target_text)
    if not chunks:
        raise ValueError("Empty target text")

    tts = m.voxcpm.tts_model
    sr = m.sample_rate
    original_ref = prompt_cache.get("ref_audio_feat") if prompt_cache else None
    current_cache = prompt_cache
    all_wavs: list = []

    for i, chunk in enumerate(chunks):
        logger.info("[Chunked %d/%d] %s", i + 1, len(chunks), chunk[:60])
        wav, _, audio_feat = tts.generate_with_prompt_cache(
            target_text=f"({style}){chunk}" if style else chunk,
            prompt_cache=current_cache,
            cfg_value=cfg_value,
            inference_timesteps=inference_timesteps,
        )
        all_wavs.append(wav.squeeze(0).cpu().numpy())
        # Insert silence between chunks (not after the last one)
        if i < len(chunks) - 1:
            pause = _pause_samples(chunk, pause_scale, sr)
            if len(pause):
                all_wavs.append(pause)
        if not style:
            current_cache = _rolling_cache(original_ref, chunk, audio_feat)

    result = np.concatenate(all_wavs, axis=-1)
    if abs(speed - 1.0) > 0.02:
        result = _apply_speed(result, speed)
    return result


def _generate_chunked_streaming(
    m, target_text: str, prompt_cache: dict,
    cfg_value: float, inference_timesteps: int,
    pause_scale: float = 1.0, speed: float = 1.0, style: str = "",
):
    """Yield numpy waveforms as they are generated: patch by patch within each text chunk (first
    audio after a few patches, not after the whole chunk), silence between chunks. Each chunk
    continues from the previous one's features (rolling cache).

    pause_scale: silence multiplier between chunks.
    speed: time-stretch factor per chunk; anything but 1.0 needs the whole chunk, so it is not
    streamed within the chunk.
    style: as in _generate_chunked.
    """
    chunks = split_text_into_chunks(target_text)
    if not chunks:
        return

    tts = m.voxcpm.tts_model
    sr = m.sample_rate
    original_ref = prompt_cache.get("ref_audio_feat") if prompt_cache else None
    current_cache = prompt_cache

    for i, chunk in enumerate(chunks):
        logger.info("[Chunked Stream %d/%d] %s", i + 1, len(chunks), chunk[:60])
        kwargs = dict(target_text=f"({style}){chunk}" if style else chunk, prompt_cache=current_cache, cfg_value=cfg_value,
                      inference_timesteps=inference_timesteps)
        if abs(speed - 1.0) > 0.02:
            wav, _, audio_feat = tts.generate_with_prompt_cache(**kwargs)
            yield _apply_speed(wav.squeeze(0).cpu().numpy(), speed)
        else:
            feats = None
            for wav, _, feats in tts.generate_with_prompt_cache_streaming(**kwargs):
                yield wav.squeeze(0).cpu().numpy()
            if feats is None:
                raise RuntimeError(f"voxcpm generated nothing for {chunk[:30]!r}")
            # the growing list of [1, 1, p, d] patches (prompt context first), as the
            # non-streaming call returns it concatenated
            audio_feat = torch.cat(feats, dim=1).squeeze(0).cpu()
        if i < len(chunks) - 1:
            pause = _pause_samples(chunk, pause_scale, sr)
            if len(pause):
                yield pause
        if not style:
            current_cache = _rolling_cache(original_ref, chunk, audio_feat)


@app.get("/", response_class=HTMLResponse)
async def index():
    html = (STATIC_DIR / "index.html").read_text(encoding="utf-8")
    console_url = os.environ.get("TUQU_CONSOLE_URL", "").strip()
    if console_url:
        banner = (
            '<div style="background:#c6f432;color:#10140a;padding:10px 16px;font:600 14px/1.5 system-ui,sans-serif;'
            'text-align:center;position:sticky;top:0;z-index:9999">'
            f'当前页面是内部语音合成子服务（VoxCPM）。图趣千颜主控台请访问：<a href="{console_url}" '
            f'style="color:#10140a;text-decoration:underline;font-weight:700">{console_url}</a></div>'
        )
        html = html.replace("<body>", f"<body>{banner}", 1) if "<body>" in html else banner + html
    return html


@app.post("/api/voice-design")
async def voice_design(
    text: str = Form(...),
    description: str = Form(""),
    cfg_value: float = Form(2.0),
    inference_timesteps: int = Form(10),
    speed: float = Form(1.0),
    seed: int = Form(-1),
):
    """Voice Design: create a voice from description + synthesize text."""
    text = text.strip()
    if not text:
        raise HTTPException(400, "Target text is required.")

    description = description.strip()
    final_text = f"({description}){text}" if description else text

    logger.info("[Voice Design] description=%s, text=%s, speed=%.2f", description[:60], text[:60], speed)

    m = get_mgr()
    seed = _pick_seed(seed)

    def _synthesize() -> Path:
        _seed_rng(seed)
        wav = m.voxcpm.generate(
            text=final_text,
            cfg_value=cfg_value,
            inference_timesteps=inference_timesteps,
        )
        if abs(speed - 1.0) > 0.02:
            wav = _apply_speed(wav, speed)
        return save_wav(wav, m.sample_rate)

    out = await asyncio.to_thread(_synthesize)
    return FileResponse(str(out), media_type="audio/wav", filename="voice_design.wav",
                        headers={"X-Seed": str(seed)})


def _wav_header(sample_rate: int, num_channels: int = 1, bits_per_sample: int = 16) -> bytes:
    """Build a WAV header with sizes set to max uint32 (streaming-friendly)."""
    byte_rate = sample_rate * num_channels * bits_per_sample // 8
    block_align = num_channels * bits_per_sample // 8
    max_u32 = 0xFFFFFFFF
    header = struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF", max_u32, b"WAVE",
        b"fmt ", 16, 1, num_channels,
        sample_rate, byte_rate, block_align, bits_per_sample,
        b"data", max_u32,
    )
    return header


def _trim_edges(patches, sample_rate):
    """Keep 80 ms before speech and 160 ms after it. Preserve pauses inside a sentence."""
    started = False
    quiet = []
    for patch in patches:
        samples = patch.reshape(-1)
        active = np.flatnonzero(np.abs(samples) > 0.005)
        if not active.size:
            quiet.append(samples)
            continue
        first, end = active[0], active[-1] + 1
        block = np.concatenate([*quiet, samples[:end]]) if quiet else samples[:end]
        quiet.clear()
        if not started:
            onset = block.size - (end - first)
            block = block[max(0, onset - round(sample_rate * 0.08)):]
        yield block
        started = True
        if end < samples.size:
            quiet.append(samples[end:])
    if quiet:
        yield np.concatenate(quiet)[:round(sample_rate * 0.16)]


def _float32_to_int16_bytes(chunk: np.ndarray) -> bytes:
    clipped = np.clip(chunk, -1.0, 1.0)
    return (clipped * 32767).astype(np.int16).tobytes()


@app.post("/api/voice-design/stream")
async def voice_design_stream(
    text: str = Form(...),
    description: str = Form(""),
    cfg_value: float = Form(2.0),
    inference_timesteps: int = Form(10),
    speed: float = Form(1.0),
    seed: int = Form(-1),
):
    """Streaming Voice Design: yields WAV audio chunks as they are generated."""
    text = text.strip()
    if not text:
        raise HTTPException(400, "Target text is required.")

    description = description.strip()
    final_text = f"({description}){text}" if description else text
    logger.info("[Voice Design Stream] description=%s, text=%s, speed=%.2f", description[:60], text[:60], speed)

    m = get_mgr()
    sr = await asyncio.to_thread(lambda: m.sample_rate)
    apply_speed = abs(speed - 1.0) > 0.02
    seed = _pick_seed(seed)

    def audio_stream():
        yield _wav_header(sr)
        _seed_rng(seed)
        if not apply_speed:
            for chunk in m.voxcpm.generate_streaming(
                text=final_text,
                cfg_value=cfg_value,
                inference_timesteps=inference_timesteps,
            ):
                yield _float32_to_int16_bytes(chunk)
        else:
            # Buffer all chunks so time-stretch can work on the full signal
            raw_chunks = list(m.voxcpm.generate_streaming(
                text=final_text,
                cfg_value=cfg_value,
                inference_timesteps=inference_timesteps,
            ))
            if raw_chunks:
                full = np.concatenate([
                    c if isinstance(c, np.ndarray) else c.cpu().numpy()
                    for c in raw_chunks
                ], axis=-1)
                full = _apply_speed(full, speed)
                yield _float32_to_int16_bytes(full)

    return StreamingResponse(
        audio_stream(),
        media_type="audio/wav",
        headers={"X-Sample-Rate": str(sr), "X-Seed": str(seed)},
    )


def _build_and_generate(m, target_text: str, ref_path: str, ref_text: str,
                        cfg_value: float, inference_timesteps: int,
                        prompt_cache: dict = None, streaming: bool = False):
    """Build generation kwargs from either a saved prompt_cache or a reference audio path."""
    if prompt_cache is not None:
        func = m.voxcpm.tts_model.generate_with_prompt_cache_streaming if streaming else m.voxcpm.tts_model.generate_with_prompt_cache
        kwargs = dict(
            target_text=target_text,
            prompt_cache=prompt_cache,
            cfg_value=cfg_value,
            inference_timesteps=inference_timesteps,
        )
        if streaming:
            def _stream():
                for wav, _, _ in func(**kwargs):
                    yield wav.squeeze(0).cpu().numpy()
            return _stream()
        else:
            wav, _, _ = func(**kwargs)
            return wav.squeeze(0).cpu().numpy()

    generate_kwargs = dict(
        text=target_text,
        reference_wav_path=ref_path,
        cfg_value=cfg_value,
        inference_timesteps=inference_timesteps,
    )
    if ref_text:
        generate_kwargs["prompt_wav_path"] = ref_path
        generate_kwargs["prompt_text"] = ref_text

    if streaming:
        return m.voxcpm.generate_streaming(**generate_kwargs)
    else:
        return m.voxcpm.generate(**generate_kwargs)


# ------------------------------------------------------------------ #
#  Voice Profile Management
# ------------------------------------------------------------------ #

def _voice_meta_path(voice_id: str) -> Path:
    return VOICES_DIR / voice_id / "meta.json"


def _voice_cache_path(voice_id: str) -> Path:
    return VOICES_DIR / voice_id / "prompt_cache.pt"


@app.post("/api/voices")
async def save_voice(
    name: str = Form(...),
    reference_audio: UploadFile = File(...),
    reference_text: str = Form(""),
    auto_transcribe: bool = Form(False),
):
    """Save a voice profile: encode reference audio once, reuse forever."""
    name = name.strip()
    if not name:
        raise HTTPException(400, "Voice name is required.")

    suffix = Path(reference_audio.filename or "ref.wav").suffix or ".wav"
    tmp = tempfile.NamedTemporaryFile(delete=False, suffix=suffix, dir=str(OUTPUT_DIR))
    try:
        content = await reference_audio.read()
        tmp.write(content)
        tmp.close()
        ref_path = tmp.name

        m = get_mgr()
        ref_text = reference_text.strip()

        def _encode_and_store() -> dict:
            rt = ref_text
            if not rt and (auto_transcribe or os.getenv("VOXCPM_STABLE_VOICE") == "1"):
                logger.info("[Save Voice] Auto-transcribing reference audio...")
                try:
                    rt = m.recognize(ref_path)
                    logger.info("[Save Voice] ASR result: %s", rt[:80])
                finally:
                    if getattr(m, "_asr", None) is not None and os.getenv("VOXCPM_KEEP_ASR") != "1":
                        m._asr = None
                        _trim_process_heap()
                        if torch.cuda.is_available():
                            torch.cuda.empty_cache()
            return _store_voice(m, name, ref_path, rt)

        return JSONResponse(await asyncio.to_thread(_encode_and_store))

    finally:
        try:
            os.unlink(tmp.name)
        except OSError:
            pass


def _store_voice(m, name: str, ref_path: str, ref_text: str, **extra) -> dict:
    """Encode the reference once into a prompt cache and save it as a voice; returns its meta."""
    build_kwargs: dict = dict(reference_wav_path=ref_path)
    if ref_text:
        build_kwargs["prompt_text"] = ref_text
        build_kwargs["prompt_wav_path"] = ref_path

    prompt_cache = m.voxcpm.tts_model.build_prompt_cache(**build_kwargs)

    voice_id = uuid.uuid4().hex[:12]
    voice_dir = VOICES_DIR / voice_id
    voice_dir.mkdir(parents=True, exist_ok=True)

    torch.save(prompt_cache, str(_voice_cache_path(voice_id)))

    meta = {
        "id": voice_id,
        "name": name,
        "has_text": bool(ref_text),
        "reference_text": ref_text,
        "created_at": time.time(),
        **extra,
    }
    _voice_meta_path(voice_id).write_text(json.dumps(meta, ensure_ascii=False), encoding="utf-8")

    logger.info("[Save Voice] Saved voice '%s' (id=%s, has_text=%s)", name, voice_id, bool(ref_text))
    return meta


@app.post("/api/voices/from-design")
async def save_designed_voice(
    text: str = Form(...),
    description: str = Form(""),
    seed: int = Form(...),
    name: str = Form(""),
    cfg_value: float = Form(2.0),
    inference_timesteps: int = Form(10),
):
    """Lock a designed voice. Voice design draws a new speaker for every sentence, even with one
    seed (the seed only repeats the same sentence; measured: speaker similarity between sentences
    0.34 with a fixed seed, 0.32 with random ones, 0.87 when cloned from one of them). This speaks
    the sentence again exactly as /api/voice-design/stream did (text, description, seed) and saves
    it as a voice: voice-clone with it keeps that speaker."""
    text, description = text.strip(), description.strip()
    if not text:
        raise HTTPException(400, "Text is required.")
    if seed < 0:
        raise HTTPException(400, "A seed is required: the voice of which sentence to keep.")

    m = get_mgr()

    def _design_and_store() -> dict:
        _seed_rng(seed)
        chunks = m.voxcpm.generate_streaming(
            text=f"({description}){text}" if description else text,
            cfg_value=cfg_value,
            inference_timesteps=inference_timesteps,
        )
        wav = np.concatenate([c if isinstance(c, np.ndarray) else c.cpu().numpy() for c in chunks], axis=-1)
        ref = save_wav(wav, m.sample_rate)
        try:
            return _store_voice(m, name.strip() or f"设计音色 seed {seed}", str(ref), text,
                                source="design", seed=seed, description=description)
        finally:
            ref.unlink(missing_ok=True)

    meta = await asyncio.to_thread(_design_and_store)
    return JSONResponse(meta)


@app.get("/api/voices")
async def list_voices():
    """List all saved voice profiles."""
    voices = []
    for d in sorted(VOICES_DIR.iterdir()):
        meta_path = d / "meta.json"
        if meta_path.exists():
            try:
                voices.append(json.loads(meta_path.read_text(encoding="utf-8")))
            except Exception:
                pass
    voices.sort(key=lambda v: v.get("created_at", 0), reverse=True)
    return voices


@app.delete("/api/voices/{voice_id}")
async def delete_voice(voice_id: str):
    """Delete a saved voice profile."""
    voice_dir = VOICES_DIR / voice_id
    if not voice_dir.exists():
        raise HTTPException(404, "Voice not found.")
    import shutil
    shutil.rmtree(voice_dir)
    logger.info("[Delete Voice] Removed voice id=%s", voice_id)
    return {"ok": True}


def _load_prompt_cache(voice_id: str) -> dict:
    cache_path = _voice_cache_path(voice_id)
    if not cache_path.exists():
        raise HTTPException(404, f"Voice profile not found: {voice_id}")
    return torch.load(str(cache_path), map_location="cpu", weights_only=False)


# ------------------------------------------------------------------ #
#  Voice Clone (supports both upload and saved voice_id)
# ------------------------------------------------------------------ #

@torch.inference_mode()
def _transcribe_features(m, ref: torch.Tensor) -> str:
    """Recover the transcript of an older voice without needing the original upload."""
    model = m.voxcpm.tts_model
    latent = ref.flatten(0, 1).T.unsqueeze(0).to(model.device)
    wav = model.audio_vae.decode(latent.float()).flatten().cpu().numpy()
    with tempfile.NamedTemporaryFile(suffix=".wav", dir=OUTPUT_DIR) as audio:
        sf.write(audio.name, wav, m.sample_rate)
        return m.recognize(audio.name).strip()


def _anchor_voice(m, voice_id: str, cache: dict) -> dict:
    if cache.get("mode") != "reference":
        return cache
    ref = cache["ref_audio_feat"]
    path = _voice_cache_path(voice_id).with_name("transcript.txt")
    if path.exists():
        text = path.read_text(encoding="utf-8").strip()
    else:
        text = _transcribe_features(m, ref)
        if text:
            path.write_text(text, encoding="utf-8")
    if not text:
        logger.warning("No transcript for voice %s, using reference audio alone", voice_id)
        return cache
    return dict(cache, mode="ref_continuation", audio_feat=ref, prompt_text=text)


def _saved_prompt(m, voice_id: str, style: str):
    cache = _load_prompt_cache(voice_id)
    # Style prompts discard the transcript, and are spoken aloud if kept in continuation mode.
    if os.getenv("VOXCPM_STABLE_VOICE") == "1":
        return _anchor_voice(m, voice_id, cache), ""
    return (_style_cache(cache) if style else cache), style


@app.post("/api/voice-clone")
async def voice_clone(
    target_text: str = Form(...),
    reference_audio: Optional[UploadFile] = File(None),
    reference_text: str = Form(""),
    auto_transcribe: bool = Form(False),
    voice_id: str = Form(""),
    cfg_value: float = Form(2.0),
    inference_timesteps: int = Form(10),
    style_prompt: str = Form(""),
    speed: float = Form(1.0),
    seed: int = Form(-1),
    pause_scale: float = Form(1.0),
):
    """Voice Clone: clone voice from reference audio or saved voice, speak target_text.

    Long text is automatically split into chunks and generated with a rolling
    prompt cache so that quality and speaker identity stay consistent.

    style_prompt: optional natural-language description of tone/emotion/style,
    e.g. "开心地、语速轻快". Each chunk becomes "(style_prompt)chunk", cloned from the reference
    audio alone (see _style_cache).
    speed: time-stretch factor (1.0 = original, 0.7 = 30% slower).
    pause_scale: silence multiplier between chunks (1.0 = natural pauses).
    """
    target_text = target_text.strip()
    if not target_text:
        raise HTTPException(400, "Target text is required.")

    style_prompt = style_prompt.strip()
    if style_prompt:
        logger.info("[Voice Clone] style_prompt requested: %s", style_prompt[:60])

    m = get_mgr()
    voice_id = voice_id.strip()
    seed = _pick_seed(seed)
    headers = {"X-Seed": str(seed)}

    if voice_id:
        logger.info("[Voice Clone - Saved] voice_id=%s, speed=%.2f, pause=%.2f", voice_id, speed, pause_scale)

        def _clone_saved() -> Path:
            prompt_cache, sp = _saved_prompt(m, voice_id, style_prompt)
            _seed_rng(seed)
            wav = _generate_chunked(m, target_text, prompt_cache, cfg_value, inference_timesteps,
                                    pause_scale=pause_scale, speed=speed, style=sp)
            return save_wav(wav, m.sample_rate)

        out = await asyncio.to_thread(_clone_saved)
        return FileResponse(str(out), media_type="audio/wav", filename="voice_clone.wav", headers=headers)

    if reference_audio is None:
        raise HTTPException(400, "Either reference_audio or voice_id is required.")

    suffix = Path(reference_audio.filename or "ref.wav").suffix or ".wav"
    tmp = tempfile.NamedTemporaryFile(delete=False, suffix=suffix, dir=str(OUTPUT_DIR))
    try:
        content = await reference_audio.read()
        tmp.write(content)
        tmp.close()
        ref_path = tmp.name

        ref_text = reference_text.strip()

        def _clone_uploaded() -> Path:
            rt = ref_text
            if not rt and auto_transcribe:
                logger.info("[Voice Clone] Auto-transcribing reference audio...")
                rt = m.recognize(ref_path)
                logger.info("[Voice Clone] ASR result: %s", rt[:80])

            if rt:
                logger.info("[Voice Clone - Ultimate] prompt_text=%s", rt[:60])
            else:
                logger.info("[Voice Clone - Controllable] reference only")

            prompt_cache = _build_prompt_cache_from_ref(m, ref_path, rt)
            if style_prompt:
                prompt_cache = _style_cache(prompt_cache)
            _seed_rng(seed)
            wav = _generate_chunked(m, target_text, prompt_cache, cfg_value, inference_timesteps,
                                    pause_scale=pause_scale, speed=speed, style=style_prompt)
            return save_wav(wav, m.sample_rate)

        out = await asyncio.to_thread(_clone_uploaded)
        return FileResponse(str(out), media_type="audio/wav", filename="voice_clone.wav", headers=headers)

    finally:
        try:
            os.unlink(tmp.name)
        except OSError:
            pass


@app.post("/api/voice-clone/stream")
async def voice_clone_stream(
    target_text: str = Form(...),
    reference_audio: Optional[UploadFile] = File(None),
    reference_text: str = Form(""),
    auto_transcribe: bool = Form(False),
    voice_id: str = Form(""),
    cfg_value: float = Form(2.0),
    inference_timesteps: int = Form(10),
    style_prompt: str = Form(""),
    speed: float = Form(1.0),
    seed: int = Form(-1),
    pause_scale: float = Form(1.0),
):
    """Streaming Voice Clone: yields WAV audio chunk-by-chunk for long text."""
    target_text = target_text.strip()
    if not target_text:
        raise HTTPException(400, "Target text is required.")

    style_prompt = style_prompt.strip()
    if style_prompt:
        logger.info("[Voice Clone Stream] style_prompt requested: %s", style_prompt[:60])

    m = get_mgr()
    sr = await asyncio.to_thread(lambda: m.sample_rate)
    voice_id = voice_id.strip()
    seed = _pick_seed(seed)

    if voice_id:
        logger.info("[Voice Clone Stream - Saved] voice_id=%s, speed=%.2f, pause=%.2f", voice_id, speed, pause_scale)
        prompt_cache, style_prompt = await asyncio.to_thread(_saved_prompt, m, voice_id, style_prompt)

        def audio_stream_cached():
            yield _wav_header(sr)
            _seed_rng(seed)
            patches = _generate_chunked_streaming(
                m, target_text, prompt_cache, cfg_value, inference_timesteps,
                pause_scale=pause_scale, speed=speed, style=style_prompt,
            )
            if os.getenv("VOXCPM_STABLE_VOICE") == "1":
                patches = _trim_edges(patches, sr)
            for wav_chunk in patches:
                yield _float32_to_int16_bytes(wav_chunk)

        return StreamingResponse(
            audio_stream_cached(),
            media_type="audio/wav",
            headers={"X-Sample-Rate": str(sr), "X-Seed": str(seed)},
        )

    if reference_audio is None:
        raise HTTPException(400, "Either reference_audio or voice_id is required.")

    suffix = Path(reference_audio.filename or "ref.wav").suffix or ".wav"
    tmp = tempfile.NamedTemporaryFile(delete=False, suffix=suffix, dir=str(OUTPUT_DIR))
    content = await reference_audio.read()
    tmp.write(content)
    tmp.close()
    ref_path = tmp.name

    ref_text = reference_text.strip()

    def _prepare_stream_cache():
        rt = ref_text
        if not rt and auto_transcribe:
            logger.info("[Voice Clone Stream] Auto-transcribing reference audio...")
            rt = m.recognize(ref_path)
            logger.info("[Voice Clone Stream] ASR result: %s", rt[:80])

        if rt:
            logger.info("[Voice Clone Stream - Ultimate] prompt_text=%s", rt[:60])
        else:
            logger.info("[Voice Clone Stream - Controllable] reference only")

        pc = _build_prompt_cache_from_ref(m, ref_path, rt)
        if style_prompt:
            pc = _style_cache(pc)
        return pc

    prompt_cache = await asyncio.to_thread(_prepare_stream_cache)

    def audio_stream():
        yield _wav_header(sr)
        _seed_rng(seed)
        try:
            for wav_chunk in _generate_chunked_streaming(
                m, target_text, prompt_cache, cfg_value, inference_timesteps,
                pause_scale=pause_scale, speed=speed, style=style_prompt,
            ):
                yield _float32_to_int16_bytes(wav_chunk)
        finally:
            try:
                os.unlink(ref_path)
            except OSError:
                pass

    return StreamingResponse(
        audio_stream(),
        media_type="audio/wav",
        headers={"X-Sample-Rate": str(sr), "X-Seed": str(seed)},
    )


@app.post("/api/asr")
async def asr(audio: UploadFile = File(...)):
    """Transcribe an audio file using the ASR model."""
    suffix = Path(audio.filename or "asr.wav").suffix or ".wav"
    tmp = tempfile.NamedTemporaryFile(delete=False, suffix=suffix, dir=str(OUTPUT_DIR))
    try:
        content = await audio.read()
        tmp.write(content)
        tmp.close()

        m = get_mgr()
        text = await asyncio.to_thread(m.recognize, tmp.name)
        return {"text": text}
    except Exception as e:
        logger.error("ASR failed: %s", e)
        raise HTTPException(500, f"ASR recognition failed: {e}")
    finally:
        try:
            os.unlink(tmp.name)
        except OSError:
            pass


@app.get("/api/health")
async def health():
    return {
        "status": "ok",
        "device": get_mgr().device,
        "model_id": get_mgr().model_id,
    }


@app.post("/api/free")
async def free():
    """Unload VoxCPM and the ASR model and release their VRAM (the next request loads them again).

    Call it before another job needs this GPU's memory. A generation already
    running keeps its own reference to the model, so its memory is released when it finishes.
    """
    m = get_mgr()
    loaded = [name for name, model in (("voxcpm", m._voxcpm), ("asr", m._asr)) if model is not None]
    m._voxcpm = None
    m._asr = None
    import gc

    gc.collect()
    if torch.cuda.is_available():
        torch.cuda.empty_cache()
    logger.info("[Free] unloaded %s", ", ".join(loaded) or "nothing")
    return {"ok": True, "unloaded": loaded}


if __name__ == "__main__":
    import argparse

    import uvicorn

    parser = argparse.ArgumentParser(description="VoxCPM Studio Web App")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18808)
    parser.add_argument("--model-id", type=str, default="openbmb/VoxCPM2")
    args = parser.parse_args()

    os.environ["VOXCPM_MODEL_ID"] = args.model_id
    log_level = "warning" if os.environ.get("TUQU_INTERNAL_SERVICE") == "1" else "info"
    uvicorn.run(app, host=args.host, port=args.port, log_level=log_level)

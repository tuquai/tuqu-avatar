"""Speech to text for the viewer page: POST a recording, get its text. Bound to 127.0.0.1; LiveTalking checks who may
call it.

The words come from Qwen3-ASR (QWEN_ASR_URL, its own process on the GPU, see run.sh), given the host's profile and the
recent chat as context so names like 蒂法 and 神罗 come out right. SenseVoiceSmall, on a few CPU threads here, answers
when Qwen3-ASR is not set or fails. A VAD decides first whether anything was said: both models hear words in silence."""

import argparse
import logging
import os
import re
import subprocess
import tempfile
import threading

os.environ["CUDA_VISIBLE_DEVICES"] = ""  # before torch is loaded: the GPU part is Qwen3-ASR's process

import requests
import uvicorn
from fastapi import FastAPI, HTTPException, Request
from fastapi.concurrency import run_in_threadpool

THREADS = int(os.environ.get("STT_THREADS", 2))
# Before funasr imports torch (load()): torch's OpenMP pools would otherwise start at one thread per
# core and torch.set_num_threads() later cannot shrink them (measured: importing torch cost 3.4 CPU-s
# at the default, 0.7 CPU-s at 2 threads).
os.environ.setdefault("OMP_NUM_THREADS", str(THREADS))
os.environ.setdefault("MKL_NUM_THREADS", str(THREADS))
QWEN_URL = os.environ.get("QWEN_ASR_URL", "")  # "" is SenseVoice only
# Left to guess, it now and then took a Chinese "Tifa，你今天心情怎么样" for English and wrote a translation. Told
# Chinese, it still keeps the names in English letters. "auto" lets it guess again (viewers who speak other languages).
QWEN_LANGUAGE = os.environ.get("QWEN_ASR_LANGUAGE", "Chinese")
QWEN_TIMEOUT = 5  # s; well inside LiveTalking's 15, so SenseVoice still has time to answer
MAX_SECONDS = 35
MAX_CONTEXT = 800  # characters; a longer prompt is slower
DECODE_TIMEOUT = 10  # s
# The demuxer is named from the type, so ffmpeg never guesses one that follows references inside the file (a playlist).
# audio/wav: the clips of automatic conversation (LiveTalking/web/vad/segments.mjs).
DEMUXERS = {"audio/webm": "matroska", "audio/ogg": "ogg", "audio/mp4": "mov", "audio/wav": "wav"}

VAD = "iic/speech_fsmn_vad_zh-cn-16k-common-pytorch"  # funasr's "fsmn-vad"
SENSEVOICE = "iic/SenseVoiceSmall"
MODELS = os.path.join(os.environ.get("MODELSCOPE_CACHE", os.path.expanduser("~/.cache/modelscope/hub")), "models")

logger = logging.getLogger("stt")
app = FastAPI(title="Speech to text")
model = None  # SenseVoice, with its own VAD
vad = None
lock = threading.Lock()  # the CPU models, one recording at a time


def cached(model_id):
    """The downloaded copy of a model when there is one. Given an id, funasr asks modelscope.cn about it on every start,
    and does not load it at all when the site does not answer (a 403 once kept speech to text down)."""
    path = os.path.join(MODELS, model_id)
    return path if os.path.isdir(path) else model_id


def _release_unused_ram(*model_dirs):
    """Return temporary checkpoint heap arenas (~1.7 GB after torch.load) and file page cache to OS."""
    import ctypes
    import gc

    if hasattr(os, "posix_fadvise") and hasattr(os, "POSIX_FADV_DONTNEED"):
        for d in model_dirs:
            pt = os.path.join(d, "model.pt")
            if os.path.isfile(pt):
                try:
                    with open(pt, "rb") as f:
                        os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
                except OSError:
                    pass
    gc.collect()
    try:
        ctypes.CDLL("libc.so.6").malloc_trim(0)
    except Exception:
        pass


def load():
    from funasr import AutoModel
    import torch

    global model, vad
    torch.set_num_threads(THREADS)
    vad_path = cached(VAD)
    sv_path = cached(SENSEVOICE)
    first_download = not (os.path.isdir(vad_path) and os.path.isdir(sv_path))
    if first_download:
        logger.info("Downloading STT models (%s, %s) from ModelScope...", VAD, SENSEVOICE)
    vad = AutoModel(model=vad_path, device="cpu", disable_update=True, disable_pbar=not first_download, ncpu=THREADS)
    # ncpu: funasr otherwise resets torch to its default 4 threads (auto_model.py: ncpu = 4),
    # ignoring STT_THREADS. The VAD is passed by path and built again here: funasr's AutoModel only
    # accepts a model path, so sharing the first one would mean patching its internals.
    model = AutoModel(model=sv_path, vad_model=cached(VAD), vad_kwargs={"max_single_segment_time": 30000},
                      ncpu=THREADS, device="cpu", disable_update=True, disable_pbar=not first_download)
    _release_unused_ram(cached(VAD), cached(SENSEVOICE))


def clean(raw):
    """The words of the model's output, without SenseVoice's language, emotion and event tags; "" when no word was
    said."""
    text = re.sub(r"<\|[^|]*\|>", "", raw).strip()
    return text if any(c.isalnum() for c in text) else ""


def heard_speech(wav):
    result = vad.generate(input=wav, cache={})
    return bool(result and result[0].get("value"))


def qwen(wav, context):
    with open(wav, "rb") as f:
        r = requests.post(f"{QWEN_URL}/transcribe", files={"file": ("in.wav", f, "audio/wav")},
                          data={"language": QWEN_LANGUAGE, "context": context}, timeout=QWEN_TIMEOUT)
    r.raise_for_status()
    return r.json()["text"]


def sensevoice(wav):
    result = model.generate(input=wav, cache={}, language="auto", use_itn=True, batch_size_s=60, merge_vad=True,
                            merge_length_s=15)
    return result[0]["text"] if result else ""


def transcribe_file(data, demuxer, context=""):
    with tempfile.TemporaryDirectory() as folder:
        source, wav = os.path.join(folder, "in"), os.path.join(folder, "in.wav")
        with open(source, "wb") as f:
            f.write(data)
        decoded = subprocess.run(["ffmpeg", "-v", "error", "-f", demuxer, "-i", source, "-t", str(MAX_SECONDS),
                                  "-ar", "16000", "-ac", "1", wav], capture_output=True, timeout=DECODE_TIMEOUT)
        if decoded.returncode != 0:
            raise HTTPException(400, f"not a {demuxer} recording")
        with lock:
            if not heard_speech(wav):
                return ""
        if QWEN_URL:
            try:
                return clean(qwen(wav, context))
            except (requests.RequestException, KeyError, ValueError) as e:
                logger.warning(f"Qwen3-ASR failed, SenseVoice answers: {e!r}")
        with lock:
            return clean(sensevoice(wav))


@app.post("/transcribe")
async def transcribe(request: Request):
    """The recording as the body, its type as Content-Type; ?context= words the speaker is likely to say."""
    demuxer = DEMUXERS.get(request.headers.get("content-type", "").split(";")[0].strip())
    if demuxer is None:
        raise HTTPException(415, f"send one of {sorted(DEMUXERS)}")
    context = request.query_params.get("context", "")[:MAX_CONTEXT]
    return {"text": await run_in_threadpool(transcribe_file, await request.body(), demuxer, context)}


@app.get("/health")
def health():
    return {"status": "ok", "model_loaded": model is not None, "qwen": QWEN_URL or None}


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO)
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18809)
    args = parser.parse_args()
    load()  # before listening: run.sh waits for it, so the first viewer does not
    log_level = "warning" if os.environ.get("TUQU_INTERNAL_SERVICE") == "1" else "info"
    uvicorn.run(app, host=args.host, port=args.port, log_level=log_level)

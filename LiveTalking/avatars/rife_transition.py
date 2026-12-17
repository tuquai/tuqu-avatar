"""RIFE 4.9 (IFNet 4.7) 7-frame transition between two avatar frames (cut frame -> neutral).

Used by BaseAvatar when ClipScheduler cuts an idle/speech clip to return to neutral before
starting a new mood clip, replacing the legacy 2x fast-return.

PyTorch is imported lazily inside the loader so unit tests and processes that do not need RIFE
pay zero startup cost. If weights or CUDA are unavailable, falls back cleanly to linear crossfade.

The IFNet architecture in _build_ifnet_47 follows hzwer/Practical-RIFE (MIT License, Copyright (c)
2021 hzwer); see THIRD_PARTY_NOTICES.md.
"""
from __future__ import annotations

import os
import threading
import time
from typing import Optional

import cv2
import numpy as np

from utils.logger import logger

_LIVE_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
_DEFAULT_CANDIDATES = (
    os.path.join(_LIVE_ROOT, "models", "rife", "rife49.pth"),
    "/mnt/ssd2/ComfyUI-h3/custom_nodes/ComfyUI-Frame-Interpolation/ckpts/rife/rife49.pth",
)

_MODEL_LOCK = threading.Lock()
_CACHED_MODEL = None  # (model, device, dtype, model_path)


def find_rife_weights(explicit_path: Optional[str] = None) -> Optional[str]:
    """Return the first existing RIFE 4.9 checkpoint path, or None."""
    candidates = []
    if explicit_path:
        candidates.append(explicit_path)
    env_path = os.environ.get("RIFE_MODEL_PATH", "").strip()
    if env_path:
        candidates.append(env_path)
    candidates.extend(_DEFAULT_CANDIDATES)
    for path in candidates:
        if path and os.path.isfile(path):
            return path
    return None


def crossfade_frames(img0_bgr: np.ndarray, img1_bgr: np.ndarray, n_frames: int) -> list[np.ndarray]:
    """Generate `n_frames` linear crossfade frames strictly between img0 and img1."""
    if n_frames <= 0:
        return []
    a = img0_bgr.astype(np.float32)
    b = img1_bgr.astype(np.float32)
    out = []
    denom = float(n_frames + 1)
    for i in range(1, n_frames + 1):
        t = i / denom
        blended = cv2.addWeighted(a, 1.0 - t, b, t, 0.0)
        out.append(np.clip(blended + 0.5, 0, 255).astype(np.uint8))
    return out


def _build_ifnet_47():
    """Minimal pure-PyTorch RIFE 4.7/4.9 (IFNet) architecture with zero external dependencies."""
    import torch
    import torch.nn as nn
    import torch.nn.functional as F

    grid_cache: dict[tuple, torch.Tensor] = {}

    def warp(ten_input: torch.Tensor, ten_flow: torch.Tensor) -> torch.Tensor:
        dev = ten_flow.device
        k = (str(dev), tuple(ten_flow.shape))
        if k not in grid_cache:
            h_grid = (
                torch.linspace(-1.0, 1.0, ten_flow.shape[3], device=dev)
                .view(1, 1, 1, ten_flow.shape[3])
                .expand(ten_flow.shape[0], -1, ten_flow.shape[2], -1)
            )
            v_grid = (
                torch.linspace(-1.0, 1.0, ten_flow.shape[2], device=dev)
                .view(1, 1, ten_flow.shape[2], 1)
                .expand(ten_flow.shape[0], -1, -1, ten_flow.shape[3])
            )
            grid_cache[k] = torch.cat([h_grid, v_grid], 1)

        flow_norm = torch.cat(
            [
                ten_flow[:, 0:1, :, :] / ((ten_input.shape[3] - 1.0) / 2.0),
                ten_flow[:, 1:2, :, :] / ((ten_input.shape[2] - 1.0) / 2.0),
            ],
            1,
        )
        g = (grid_cache[k] + flow_norm).permute(0, 2, 3, 1)
        if g.dtype != ten_input.dtype:
            g = g.to(ten_input.dtype)
        return F.grid_sample(
            input=ten_input,
            grid=g,
            mode="bilinear",
            padding_mode="border",
            align_corners=True,
        )

    def conv(in_planes: int, out_planes: int, kernel_size: int = 3, stride: int = 1, padding: int = 1):
        return nn.Sequential(
            nn.Conv2d(in_planes, out_planes, kernel_size, stride, padding, bias=True),
            nn.LeakyReLU(0.2, True),
        )

    class ResConv(nn.Module):
        def __init__(self, c: int, dilation: int = 1):
            super().__init__()
            self.conv = nn.Conv2d(c, c, 3, 1, dilation, dilation=dilation, groups=1)
            self.beta = nn.Parameter(torch.ones((1, c, 1, 1)), requires_grad=True)
            self.relu = nn.LeakyReLU(0.2, True)

        def forward(self, x):
            return self.relu(self.conv(x) * self.beta + x)

    class IFBlock(nn.Module):
        def __init__(self, in_planes: int, c: int = 64):
            super().__init__()
            self.conv0 = nn.Sequential(
                conv(in_planes, c // 2, 3, 2, 1),
                conv(c // 2, c, 3, 2, 1),
            )
            self.convblock = nn.Sequential(*(ResConv(c) for _ in range(8)))
            self.lastconv = nn.Sequential(
                nn.ConvTranspose2d(c, 4 * 6, 4, 2, 1),
                nn.PixelShuffle(2),
            )

        def forward(self, x, flow=None, scale: float = 1.0):
            x = F.interpolate(x, scale_factor=1.0 / scale, mode="bilinear", align_corners=False)
            if flow is not None:
                flow = F.interpolate(flow, scale_factor=1.0 / scale, mode="bilinear", align_corners=False) / scale
                x = torch.cat((x, flow), 1)
            feat = self.convblock(self.conv0(x))
            tmp = F.interpolate(self.lastconv(feat), scale_factor=scale, mode="bilinear", align_corners=False)
            return tmp[:, :4] * scale, tmp[:, 4:5]

    class IFNet47(nn.Module):
        def __init__(self):
            super().__init__()
            self.block0 = IFBlock(7 + 8, c=192)
            self.block1 = IFBlock(8 + 4 + 8, c=128)
            self.block2 = IFBlock(8 + 4 + 8, c=96)
            self.block3 = IFBlock(8 + 4 + 8, c=64)
            self.encode = nn.Sequential(
                nn.Conv2d(3, 16, 3, 2, 1),
                nn.ConvTranspose2d(16, 4, 4, 2, 1),
            )

        def forward(self, img0, img1, timestep, scale_list=(8.0, 4.0, 2.0, 1.0), ensemble: bool = True):
            img0 = torch.clamp(img0, 0, 1)
            img1 = torch.clamp(img1, 0, 1)
            _, _, h, w = img0.shape
            ph = ((h - 1) // 64 + 1) * 64
            pw = ((w - 1) // 64 + 1) * 64
            pad = (0, pw - w, 0, ph - h)
            img0 = F.pad(img0, pad)
            img1 = F.pad(img1, pad)

            if not torch.is_tensor(timestep):
                timestep = (img0[:, :1].clone() * 0 + 1) * timestep
            else:
                timestep = timestep.repeat(1, 1, img0.shape[2], img0.shape[3])

            f0 = self.encode(img0[:, :3])
            f1 = self.encode(img1[:, :3])

            warped_img0 = img0
            warped_img1 = img1
            flow = None
            mask = None
            blocks = (self.block0, self.block1, self.block2, self.block3)

            for i, blk in enumerate(blocks):
                if flow is None:
                    flow, mask = blk(
                        torch.cat((img0[:, :3], img1[:, :3], f0, f1, timestep), 1),
                        None,
                        scale=scale_list[i],
                    )
                    if ensemble:
                        f_, m_ = blk(
                            torch.cat((img1[:, :3], img0[:, :3], f1, f0, 1 - timestep), 1),
                            None,
                            scale=scale_list[i],
                        )
                        flow = (flow + torch.cat((f_[:, 2:4], f_[:, :2]), 1)) / 2
                        mask = (mask + (-m_)) / 2
                else:
                    wf0 = warp(f0, flow[:, :2])
                    wf1 = warp(f1, flow[:, 2:4])
                    fd, m0 = blk(
                        torch.cat((warped_img0[:, :3], warped_img1[:, :3], wf0, wf1, timestep, mask), 1),
                        flow,
                        scale=scale_list[i],
                    )
                    if ensemble:
                        f_, m_ = blk(
                            torch.cat((warped_img1[:, :3], warped_img0[:, :3], wf1, wf0, 1 - timestep, -mask), 1),
                            torch.cat((flow[:, 2:4], flow[:, :2]), 1),
                            scale=scale_list[i],
                        )
                        fd = (fd + torch.cat((f_[:, 2:4], f_[:, :2]), 1)) / 2
                        mask = (m0 + (-m_)) / 2
                    else:
                        mask = m0
                    flow = flow + fd

                warped_img0 = warp(img0, flow[:, :2])
                warped_img1 = warp(img1, flow[:, 2:4])

            mask = torch.sigmoid(mask)
            merged = warped_img0 * mask + warped_img1 * (1 - mask)
            return merged[:, :, :h, :w]

    return IFNet47()


def _load_cached_rife(model_path: Optional[str] = None):
    """Load and cache RIFE 4.9 IFNet on CUDA (fp16) or CPU (fp32). Thread-safe."""
    global _CACHED_MODEL
    with _MODEL_LOCK:
        if _CACHED_MODEL is not None:
            return _CACHED_MODEL
        resolved = find_rife_weights(model_path)
        if not resolved:
            raise FileNotFoundError("rife49.pth not found (set RIFE_MODEL_PATH or place in LiveTalking/models/rife/rife49.pth)")
        t0 = time.perf_counter()
        import torch
        device = torch.device("cuda" if torch.cuda.is_available() else "cpu")
        dtype = torch.float16 if device.type == "cuda" else torch.float32
        model = _build_ifnet_47()
        state = torch.load(resolved, map_location="cpu", weights_only=True)
        model.load_state_dict(state)
        model = model.to(device=device, dtype=dtype).eval()
        dt_ms = (time.perf_counter() - t0) * 1000.0
        logger.info(f"rife: loaded {os.path.basename(resolved)} on {device.type} ({dtype}) in {dt_ms:.1f}ms")
        _CACHED_MODEL = (model, device, dtype, resolved)
        return _CACHED_MODEL


class RifeTransitioner:
    """Synthesizes `n_frames` intermediate BGR frames between two frames using RIFE 4.9.

    Falls back to crossfade if mode='crossfade' or if RIFE weights/runtime are unavailable.
    """

    def __init__(self, mode: str = "rife", model_path: Optional[str] = None,
                 ensemble: bool = True, batch_size: int = 1):
        self.mode = mode
        self.model_path = model_path
        self.ensemble = ensemble
        self.batch_size = max(1, int(batch_size))
        self._rife_failed = False
        self._infer_lock = threading.Lock()

    def warm_up(self) -> bool:
        """Pre-load RIFE weights into memory. Returns True if RIFE is ready."""
        if self.mode != "rife" or self._rife_failed:
            return False
        try:
            _load_cached_rife(self.model_path)
            return True
        except Exception as e:  # noqa: BLE001
            self._rife_failed = True
            logger.warning(f"rife: unavailable ({e}); falling back to crossfade transitions")
            return False

    def interpolate(self, img0_bgr: np.ndarray, img1_bgr: np.ndarray, n_frames: int) -> tuple[list[np.ndarray], str, float]:
        """Return (frames_bgr, backend_name, elapsed_ms) for `n_frames` intermediate frames."""
        t0 = time.perf_counter()
        if n_frames <= 0:
            return [], self.mode, 0.0
        if self.mode == "rife" and not self._rife_failed:
            try:
                frames = self._run_rife(img0_bgr, img1_bgr, n_frames)
                return frames, "rife", (time.perf_counter() - t0) * 1000.0
            except Exception as e:  # noqa: BLE001
                self._rife_failed = True
                logger.warning(f"rife: inference failed ({e}); falling back to crossfade")
        frames = crossfade_frames(img0_bgr, img1_bgr, n_frames)
        return frames, "crossfade", (time.perf_counter() - t0) * 1000.0

    def _run_rife(self, img0_bgr: np.ndarray, img1_bgr: np.ndarray, n_frames: int) -> list[np.ndarray]:
        model, device, dtype, _ = _load_cached_rife(self.model_path)
        import torch

        timesteps = [i / float(n_frames + 1) for i in range(1, n_frames + 1)]
        with self._infer_lock, torch.inference_mode():
            t0 = (
                torch.from_numpy(img0_bgr[:, :, ::-1].copy())
                .permute(2, 0, 1)
                .unsqueeze(0)
                .to(device=device, dtype=dtype)
                / 255.0
            )
            t1 = (
                torch.from_numpy(img1_bgr[:, :, ::-1].copy())
                .permute(2, 0, 1)
                .unsqueeze(0)
                .to(device=device, dtype=dtype)
                / 255.0
            )
            outs: list[np.ndarray] = []
            for start in range(0, len(timesteps), self.batch_size):
                batch_ts = timesteps[start:start + self.batch_size]
                bs = len(batch_ts)
                x0 = t0.expand(bs, -1, -1, -1)
                x1 = t1.expand(bs, -1, -1, -1)
                tt = torch.tensor(batch_ts, dtype=dtype, device=device).view(bs, 1, 1, 1)
                mid = model(x0, x1, tt, ensemble=self.ensemble)
                mid_np = (mid.clamp(0, 1) * 255.0).round().byte().permute(0, 2, 3, 1).cpu().numpy()
                for rgb in mid_np:
                    outs.append(rgb[:, :, ::-1].copy())
            return outs

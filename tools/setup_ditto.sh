#!/usr/bin/env bash
# Build Ditto's venv for --model ditto (antgroup/ditto-talkinghead, Apache-2.0), reproducibly:
#   tools/setup_ditto.sh            # into .ditto/ of the repo (DITTO_HOME to change)
# Python 3.10, torch 2.5.1 cu121, TensorRT 8.6.1 (Ditto's prebuilt Ampere+ engines need exactly
# 8.6), cuDNN 8 for TensorRT kept outside the venv (torch brings cuDNN 9), checkpoints from
# huggingface digital-avatar/ditto-talkinghead (~4 GB: cfg, TensorRT engines, PyTorch weights).
# Then: tools/ditto_env.sh python tools/ditto_register.py <avatar_id>
set -euo pipefail
DITTO_HOME="${DITTO_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/.ditto}"
REPO_DIR="$DITTO_HOME/ditto-talkinghead"
DITTO_COMMIT="${DITTO_COMMIT:-c3e47eee2e626500017a0556b470d6d4182f85e8}"  # the commit this build is tested with
export UV_HTTP_TIMEOUT=300
if [ -d /usr/lib/wsl/lib ]; then
  case ":${LD_LIBRARY_PATH:-}:" in
    *:/usr/lib/wsl/lib:*) ;;
    *) export LD_LIBRARY_PATH="/usr/lib/wsl/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
  esac
fi
retry() {
  local n
  for n in 1 2 3; do
    "$@" && return 0
    [ "$n" = 3 ] || { echo "warning: attempt $n failed, retrying in 10 s: $*" >&2; sleep 10; }
  done
  return 1
}
mkdir -p "$DITTO_HOME"
[ -d "$REPO_DIR/.git" ] || git clone https://github.com/antgroup/ditto-talkinghead.git "$REPO_DIR"
git -C "$REPO_DIR" checkout -q "$DITTO_COMMIT"
cd "$DITTO_HOME"
[ -x .venv/bin/python ] || uv venv -p 3.10 .venv
. .venv/bin/activate
retry uv pip install torch==2.5.1 --index-url https://download.pytorch.org/whl/cu121
retry uv pip install numpy==2.0.1 audioread cython einops filetype imageio==2.36.1 imageio-ffmpeg \
  librosa==0.10.2.post1 numba opencv-python-headless==4.10.0.84 scikit-image scikit-learn scipy \
  soundfile tqdm mediapipe onnxruntime-gpu huggingface_hub colored cuda-python==12.6.2.post1
retry uv pip install --extra-index-url https://pypi.nvidia.com tensorrt-libs==8.6.1 tensorrt-bindings==8.6.1
# tensorrt 8.6.1's meta package does not build here; this is what it would install
SP="$(python -c 'import site; print(site.getsitepackages()[0])')"
mkdir -p "$SP/tensorrt"
printf 'import tensorrt_libs  # loads libnvinfer\nfrom tensorrt_bindings import *  # noqa\nfrom tensorrt_bindings import __version__  # noqa\n' \
  > "$SP/tensorrt/__init__.py"
retry uv pip install --target cudnn8 --no-deps nvidia-cudnn-cu12==8.9.7.29
python - <<PY
from huggingface_hub import snapshot_download
snapshot_download("digital-avatar/ditto-talkinghead", local_dir="$REPO_DIR/checkpoints",
                  allow_patterns=["ditto_cfg/*", "ditto_pytorch/*", "ditto_trt_Ampere_Plus/*"])
PY
LD_LIBRARY_PATH="$DITTO_HOME/cudnn8/nvidia/cudnn/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" python -c "import tensorrt, torch; print('tensorrt', tensorrt.__version__, 'cuda', torch.cuda.is_available())"

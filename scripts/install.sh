#!/usr/bin/env bash
# One-command setup of a fresh clone on Linux x86_64 with an NVIDIA GPU (RTX 30 / Ampere or newer).
# Safe to run again: every step skips what is already in place.
#
#   scripts/install.sh               # all steps
#   scripts/install.sh --yes         # also answer yes to installing system packages, uv and Rust
#   scripts/install.sh rife pi       # only some steps: check build ditto services rife pi rehearsal config
#
# Then start everything with ./run.sh and open http://127.0.0.1:18230/console.html
#
# What it takes care of (each was a manual step that broke fresh installs before):
#   - a release build: a debug build runs live video at about 6 fps, so avatars move in slow motion
#   - Ditto (lip sync) through tools/setup_ditto.sh, or an existing one given by DITTO_HOME
#   - one Python venv for VoxCPM (speech) and STT (listening), torch from the CUDA index
#   - the RIFE weights for smooth motion transitions, checked by SHA-256
#   - the project-local Pi CLI, and the Node.js path run.sh needs to start it
#   - the local rehearsal room (MediaMTX + a Node server): OBS streams to this machine and phones on
#     the LAN watch it, before going live on a platform
#   - config.env with the ports and paths run.sh reads
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
CONFIG="$ROOT/config.env"

export UV_HTTP_TIMEOUT="${UV_HTTP_TIMEOUT:-300}"
PYTHON_VERSION="${PYTHON_VERSION:-3.10}"
TORCH_VERSION="${TORCH_VERSION:-2.7.1}"
TORCH_INDEX="${TORCH_INDEX:-https://download.pytorch.org/whl/cu128}"
SERVICES_VENV="$ROOT/services/voxcpm/.venv"
RIFE_FILE="$ROOT/LiveTalking/models/rife/rife49.pth"
RIFE_URL="${RIFE_URL:-https://github.com/Fannovel16/ComfyUI-Frame-Interpolation/releases/download/models/rife49.pth}"
RIFE_SHA256="e55fd00f3cc184e3c65961f4bb827a9da022e78eed36b055242c0ac30000d533"
NODE_MIN="22.19.0"
RUST_MIN="1.85.0"  # edition 2024

YES=0
STEPS=()
for arg in "$@"; do
  case "$arg" in
    -y|--yes) YES=1 ;;
    -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    check|build|ditto|services|rife|pi|rehearsal|config) STEPS+=("$arg") ;;
    *) echo "unknown argument: $arg (try --help)" >&2; exit 2 ;;
  esac
done
[ ${#STEPS[@]} -gt 0 ] || STEPS=(check build ditto services rife pi rehearsal config)

log() { printf '\n\033[1;32m==> %s\033[0m\n' "$*"; }
note() { printf '    %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }
is_wsl() { [ -e /dev/dxg ] || grep -qi microsoft /proc/version 2>/dev/null; }
has_lib() {
  ldconfig -p 2>/dev/null | grep -q "$1" ||
    [ -e "/usr/lib/x86_64-linux-gnu/$1" ] ||
    [ -e "/lib/x86_64-linux-gnu/$1" ]
}
# retry CMD...: downloads of multi-GB wheels and models drop now and then; try three times
retry() {
  local n
  for n in 1 2 3; do
    "$@" && return 0
    [ "$n" = 3 ] || { warn "attempt $n failed, retrying in 10 s: $*"; sleep 10; }
  done
  return 1
}
# version_ge A B: A >= B for dotted versions
version_ge() { [ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | sed -n 1p)" = "$2" ]; }
confirm() {
  [ "$YES" = 1 ] && return 0
  [ -t 0 ] || return 1
  local answer
  read -r -p "$1 [y/N] " answer
  [[ "$answer" =~ ^[Yy] ]]
}

# config.env holds plain KEY=value lines; run.sh and tools/ditto_env.sh source it.
conf_get() {
  [ -f "$CONFIG" ] || return 0
  sed -n "s/^$1=//p" "$CONFIG" | tail -n1
}
conf_set() {
  touch "$CONFIG"
  if grep -q "^$1=" "$CONFIG"; then
    local tmp
    tmp="$(mktemp)"
    awk -v k="$1" -v v="$2" 'BEGIN{FS=OFS="="} $1==k {print k "=" v; next} {print}' "$CONFIG" >"$tmp"
    cat "$tmp" >"$CONFIG"
    rm -f "$tmp"
  else
    printf '%s=%s\n' "$1" "$2" >>"$CONFIG"
  fi
}

ditto_home() {
  local home="${DITTO_HOME:-$(conf_get DITTO_HOME)}"
  printf '%s' "${home:-$ROOT/.ditto}"
}

load_toolchains() {
  # uv and rustup install into the home directory; WSL2 puts nvidia-smi and libcuda in /usr/lib/wsl/lib
  export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
  if [ -d /usr/lib/wsl/lib ]; then
    case ":$PATH:" in *:/usr/lib/wsl/lib:*) ;; *) export PATH="$PATH:/usr/lib/wsl/lib" ;; esac
    case ":${LD_LIBRARY_PATH:-}:" in
      *:/usr/lib/wsl/lib:*) ;;
      *) export LD_LIBRARY_PATH="/usr/lib/wsl/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
    esac
  fi
}

step_check() {
  log "Checking this machine"
  load_toolchains
  [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = x86_64 ] || die "Linux x86_64 is required"

  if is_wsl; then
    note "environment: WSL2"
    local fstype
    fstype="$(df -PT "$ROOT" 2>/dev/null | awk 'END {print $2}')"
    if [[ "$ROOT" == /mnt/[a-zA-Z]/* ]] || [[ "$fstype" == 9p || "$fstype" == drvfs ]]; then
      warn "$ROOT is on a Windows-mounted drive ($fstype): 9P I/O makes 25 fps avatar frames and Python venvs slow. Prefer cloning inside WSL's Linux filesystem (e.g. ~/tuqu-avatar-github)"
    fi
  fi

  if ! has nvidia-smi; then
    if is_wsl; then
      die "no NVIDIA driver visible in WSL2 (nvidia-smi not found). Install/update the NVIDIA GeForce/RTX driver on Windows (do not install a Linux GPU driver inside WSL)"
    fi
    die "no NVIDIA driver (nvidia-smi not found). Ditto lip sync needs an NVIDIA GPU"
  fi
  local gpu cap
  gpu="$(nvidia-smi --query-gpu=name,compute_cap,memory.total --format=csv,noheader | sed -n 1p)"
  cap="$(printf '%s' "$gpu" | cut -d, -f2 | tr -d ' ')"
  note "GPU: $gpu"
  version_ge "$cap" 8.0 ||
    die "GPU compute capability $cap is too old: Ditto's prebuilt TensorRT engines need RTX 30 (Ampere) or newer"
  version_ge "$cap" 10.0 &&
    warn "compute capability $cap is newer than the tested GPUs (RTX 30/40): TensorRT 8.6 may not load Ditto's engines"

  local free_gb mem_gb
  free_gb="$(df -Pk "$ROOT" | awk 'NR==2 {print int($4/1024/1024)}')"
  note "free disk: ${free_gb} GB"
  [ "$free_gb" -ge 30 ] || warn "about 30 GB is needed (Ditto 13 GB, speech venv 7 GB, models); only ${free_gb} GB free"
  mem_gb="$(awk '/^MemTotal:/ {printf "%d", ($2 + 524288) / 1048576}' /proc/meminfo 2>/dev/null || echo 0)"
  if [ "$mem_gb" -gt 0 ]; then
    note "memory: ${mem_gb} GB"
    if is_wsl && [ "$mem_gb" -lt 12 ]; then
      warn "WSL2 only sees ${mem_gb} GB RAM (Windows defaults to 50% of host RAM). Running VoxCPM + SenseVoice + Ditto together works best with >=12 GB; consider setting memory=12GB and swap=8GB under [wsl2] in Windows %USERPROFILE%\\.wslconfig"
    fi
  fi

  # system packages: compiler, cmake, pkg-config, libopus, OpenGL/audio libs for headless/WSL, FFmpeg with x264/vpx, git, curl, python3
  local missing=()
  has cc || missing+=(build-essential)
  has cmake || missing+=(cmake)
  has pkg-config || missing+=(pkg-config)
  pkg-config --exists opus 2>/dev/null || missing+=(libopus-dev)
  has git || missing+=(git)
  has curl || missing+=(curl)
  [ -d /etc/ssl/certs ] || missing+=(ca-certificates)
  has python3 || missing+=(python3)
  has_lib libGL.so.1 || missing+=(libgl1)
  has_lib libEGL.so.1 || missing+=(libegl1)
  has_lib libGLESv2.so.2 || missing+=(libgles2)
  has_lib libsndfile.so.1 || missing+=(libsndfile1)
  if ! has ffmpeg || ! has ffprobe; then
    missing+=(ffmpeg)
  else
    # read the list whole: `ffmpeg | grep -q` makes ffmpeg die of SIGPIPE, which pipefail counts as a failure
    local encoders
    encoders="$(ffmpeg -hide_banner -encoders 2>/dev/null || true)"
    [[ "$encoders" == *libx264* && "$encoders" == *"libvpx "* ]] ||
      die "$(command -v ffmpeg) lacks libx264 or libvpx: install a full FFmpeg build (Ubuntu's ffmpeg package has both)"
  fi
  if [ ${#missing[@]} -gt 0 ]; then
    has apt-get || die "missing system packages: ${missing[*]} (install them with your package manager)"
    note "missing system packages: ${missing[*]}"
    confirm "Install them with sudo apt-get?" ||
      die "install them first: sudo apt-get install -y ${missing[*]}"
    sudo apt-get update
    sudo apt-get install -y "${missing[@]}"
  fi

  load_toolchains
  if ! has uv; then
    confirm "uv (Python package manager) is missing. Install it from astral.sh?" ||
      die "install uv first: https://docs.astral.sh/uv/getting-started/installation/"
    curl -LsSf https://astral.sh/uv/install.sh | sh
    load_toolchains
  fi
  if ! has cargo; then
    confirm "Rust is missing. Install it with rustup?" || die "install Rust first: https://rustup.rs"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
    load_toolchains
  fi
  local rust
  rust="$(rustc --version | awk '{print $2}')"
  if ! version_ge "$rust" "$RUST_MIN"; then
    has rustup || die "Rust $rust is too old (need $RUST_MIN or newer)"
    rustup update stable
  fi
  note "uv $(uv --version | awk '{print $2}'), rustc $(rustc --version | awk '{print $2}')"
}

step_build() {
  log "Building the runtime (release)"
  load_toolchains
  cargo build --locked --release
  note "built target/release/tuqu-avatar"
}

step_ditto() {
  log "Setting up Ditto (lip sync)"
  local home
  home="$(ditto_home)"
  if [ -x "$home/.venv/bin/python" ] && [ -d "$home/ditto-talkinghead/checkpoints/ditto_trt_Ampere_Plus" ]; then
    note "using the existing Ditto in $home"
  else
    load_toolchains
    note "downloading Ditto into $home (about 13 GB, this takes a while)"
    DITTO_HOME="$home" tools/setup_ditto.sh
  fi
  [ "$home" = "$ROOT/.ditto" ] || conf_set DITTO_HOME "$home"
}

step_services() {
  log "Setting up speech (VoxCPM) and listening (STT)"
  load_toolchains
  if [ ! -x "$SERVICES_VENV/bin/python" ]; then
    uv venv -p "$PYTHON_VERSION" "$SERVICES_VENV"
  fi
  local py="$SERVICES_VENV/bin/python"
  # torch from the CUDA index first, or the PyPI default build would replace it
  if ! "$py" -c "import torch, sys; sys.exit(0 if torch.__version__.startswith('$TORCH_VERSION') else 1)" 2>/dev/null; then
    retry uv pip install --python "$py" "torch==$TORCH_VERSION" "torchaudio==$TORCH_VERSION" --index-url "$TORCH_INDEX"
  fi
  # STT shares this venv: its packages are a subset (plus requests), and that saves another 7 GB
  retry uv pip install --python "$py" -r services/voxcpm/requirements.txt -r services/stt/requirements.txt \
    -c services/voxcpm/constraints.txt
  "$py" -c "import torch; assert torch.cuda.is_available(), 'CUDA is not available to torch'; print('    torch', torch.__version__, 'CUDA ok')"
  mkdir -p "$ROOT/data/voices"
  note "models download on first start (VoxCPM2 and SenseVoice, a few GB)"
}

step_rife() {
  log "Fetching the RIFE weights (smooth transitions between motions)"
  if [ -f "$RIFE_FILE" ] && [ "$(sha256sum "$RIFE_FILE" | cut -d' ' -f1)" = "$RIFE_SHA256" ]; then
    note "already in place"
    return
  fi
  mkdir -p "$(dirname "$RIFE_FILE")"
  curl -fL --retry 3 --retry-all-errors -o "$RIFE_FILE.part" "$RIFE_URL"
  [ "$(sha256sum "$RIFE_FILE.part" | cut -d' ' -f1)" = "$RIFE_SHA256" ] ||
    { rm -f "$RIFE_FILE.part"; die "rife49.pth checksum mismatch from $RIFE_URL"; }
  mv "$RIFE_FILE.part" "$RIFE_FILE"
  note "saved $RIFE_FILE"
}

# node_ready WHAT STEP: Node.js new enough is on PATH, or say what is skipped and how to add it later
node_ready() {
  local node_dir="${NODE_BIN_DIR:-$(conf_get NODE_BIN_DIR)}"
  [ -n "$node_dir" ] && export PATH="$node_dir:$PATH"
  if ! has node || ! has npm; then
    warn "Node.js $NODE_MIN or newer is not installed: skipping $1. Install Node, then run scripts/install.sh $2"
    return 1
  fi
  local version
  version="$(node --version | tr -d v)"
  if ! version_ge "$version" "$NODE_MIN"; then
    warn "Node.js $version is older than $NODE_MIN: skipping $1. Upgrade Node, then run scripts/install.sh $2"
    return 1
  fi
}

# The address phones and OBS reach this machine at: the source address of the default route.
lan_ip() { ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p'; }

step_pi() {
  log "Installing Pi (optional: model login, tools and subscriptions)"
  node_ready Pi pi || return 0
  scripts/install-pi.sh
  # Pi is a Node script (#!/usr/bin/env node). Services started outside a login shell (systemd,
  # service managers) do not see nvm's PATH, so run.sh puts this directory on PATH.
  conf_set NODE_BIN_DIR "$(dirname "$(command -v node)")"
}

step_rehearsal() {
  log "Setting up the local rehearsal room (OBS streams here, phones on the LAN watch)"
  node_ready "the rehearsal room" rehearsal || return 0
  if [ -x data/rehearsal/bin/mediamtx ] && [ -d services/rehearsal/node_modules ]; then
    note "already in place"
  else
    retry bash services/rehearsal/install.sh
  fi
  conf_set NODE_BIN_DIR "$(dirname "$(command -v node)")"
  local ip
  ip="$(conf_get ROOM_IP)"
  if [ -z "$ip" ]; then
    ip="$(lan_ip)"
    if [ -n "$ip" ]; then conf_set ROOM_IP "$ip"; else
      warn "no LAN address found: set ROOM_IP in config.env to this machine's LAN IP to use the rehearsal room"
    fi
  fi
  [ -z "$ip" ] || note "phones and OBS reach the room at http://$ip:18250 and rtmp://$ip:1935"
}

step_config() {
  log "Writing config.env"
  [ -n "$(conf_get TUQU_AVATAR_PORT)" ] || conf_set TUQU_AVATAR_PORT 18230
  [ -n "$(conf_get TUQU_AVATAR_HOST)" ] || conf_set TUQU_AVATAR_HOST 127.0.0.1
  [ -n "$(conf_get VOXCPM_PORT)" ] || conf_set VOXCPM_PORT 18808
  [ -n "$(conf_get STT_PORT)" ] || conf_set STT_PORT 18809
  note "$CONFIG"
  sed 's/^/      /' "$CONFIG"
}

for step in "${STEPS[@]}"; do "step_$step"; done

log "Done"
note "Start:  ./run.sh            (foreground; ./run.sh start runs it in the background)"
note "Open:   http://127.0.0.1:$(conf_get TUQU_AVATAR_PORT)/console.html"

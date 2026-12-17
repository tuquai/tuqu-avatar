#!/usr/bin/env bash
# Start Tuqu Avatar: VoxCPM (speech), STT (listening) and the runtime, configured by config.env
# (written by scripts/install.sh).
#
#   ./run.sh                    foreground; Ctrl+C stops everything
#   ./run.sh voice              standalone voice service sharing the same CUDA MPS daemon
#   ./run.sh start              in the background (log: data/logs/run.log)
#   ./run.sh stop | restart | status | logs [lines]
#
# config.env keys: TUQU_AVATAR_HOST, TUQU_AVATAR_PORT, VOXCPM_PORT, STT_PORT, DITTO_HOME,
# NODE_BIN_DIR, ROOM_IP. Set VOXCPM_URL or STT_URL to use a speech or listening service that runs
# elsewhere; a healthy service already on VOXCPM_PORT or STT_PORT is used as is. TUQU_AVATAR_MPS=0
# turns off CUDA MPS; TUQU_AVATAR_REHEARSAL=0 does not start the local rehearsal room.
set -euo pipefail

ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"
if [ -d /usr/lib/wsl/lib ]; then
  case ":$PATH:" in *:/usr/lib/wsl/lib:*) ;; *) export PATH="$PATH:/usr/lib/wsl/lib" ;; esac
  case ":${LD_LIBRARY_PATH:-}:" in
    *:/usr/lib/wsl/lib:*) ;;
    *) export LD_LIBRARY_PATH="/usr/lib/wsl/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
  esac
fi
if [ -f config.env ]; then set -a; . ./config.env; set +a; fi

HOST="${TUQU_AVATAR_HOST:-127.0.0.1}"
PORT="${TUQU_AVATAR_PORT:-18230}"
HTTPS_PORT="${TUQU_AVATAR_HTTPS_PORT:-${HTTPS_PORT:-}}"
if [ -z "$HTTPS_PORT" ] && [ "$HOST" != 127.0.0.1 ] && [ "$HOST" != localhost ]; then
  HTTPS_PORT=$((PORT + 10))
fi
VOXCPM_PORT="${VOXCPM_PORT:-18808}"
STT_PORT="${STT_PORT:-18809}"
BIN="$ROOT/target/release/tuqu-avatar"
SERVICES_PY="$ROOT/services/voxcpm/.venv/bin/python"
STT_PY="$ROOT/services/stt/.venv/bin/python"
[ -x "$STT_PY" ] || STT_PY="$SERVICES_PY"
LOG_DIR="$ROOT/data/logs"
PID_FILE="$ROOT/data/run.pid"
HEALTH="http://127.0.0.1:$PORT/api/admin/sessions"

die() { echo "error: $*" >&2; exit 1; }
up() { curl -fsS -o /dev/null --max-time 2 "$1" 2>/dev/null; }
port_busy() { (exec 3<>"/dev/tcp/${2:-127.0.0.1}/$1") 2>/dev/null; }
lan_ip() { ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p'; }
active_lan_ip() {
  local ip="${ROOM_IP:-}"
  if [ -z "$ip" ] || ! ip -4 -o addr show 2>/dev/null | grep -q " $ip/"; then
    ip="$(lan_ip)"
  fi
  printf '%s' "$ip"
}

# Mobile browsers require HTTPS (secure context) for camera and microphone on LAN IPs. Reuse an
# existing certificate in data/tls/<ip>.crt, or generate an 825-day self-signed CA cert with SANs.
setup_tls() {
  TLS_ARGS=()
  TLS_LAN_IP=""
  [ "${HTTPS_PORT:-0}" -gt 0 ] || return 0
  local ip
  ip="$(active_lan_ip)"
  ip="${ip:-127.0.0.1}"
  TLS_LAN_IP="$ip"
  export TLS_CERT="${TLS_CERT:-$ROOT/data/tls/$ip.crt}"
  export TLS_KEY="${TLS_KEY:-$ROOT/data/tls/$ip.key}"
  if [ ! -f "$TLS_CERT" ] || [ ! -f "$TLS_KEY" ]; then
    command -v openssl >/dev/null || {
      echo "warning: openssl not found; HTTPS on port $HTTPS_PORT disabled (mobile camera/mic needs HTTPS)" >&2
      HTTPS_PORT=0
      return 0
    }
    mkdir -p "$(dirname -- "$TLS_CERT")"
    openssl req -x509 -newkey rsa:2048 -nodes -days 825 -subj "/CN=$ip" \
      -keyout "$TLS_KEY" -out "$TLS_CERT" \
      -addext "basicConstraints=critical,CA:TRUE" \
      -addext "subjectAltName=IP:$ip,IP:127.0.0.1,DNS:localhost" 2>/dev/null
    chmod 600 "$TLS_KEY"
  fi
  port_busy "$HTTPS_PORT" && die "HTTPS port $HTTPS_PORT is already in use: set HTTPS_PORT in config.env"
  TLS_ARGS=(--https-port "$HTTPS_PORT" --tls-cert "$TLS_CERT" --tls-key "$TLS_KEY")
}

# The local rehearsal room (services/rehearsal): OBS streams to it, phones on the LAN watch. It is
# optional, so it is not one of the processes whose exit stops everything.
start_rehearsal() {
  [ "${TUQU_AVATAR_REHEARSAL:-1}" != 0 ] || return 0
  [ -x data/rehearsal/bin/mediamtx ] && [ -d services/rehearsal/node_modules ] || {
    echo "rehearsal room: not installed (scripts/install.sh rehearsal)"; return 0; }
  command -v node >/dev/null || { echo "warning: rehearsal room needs Node.js; not started" >&2; return 0; }
  local ip="${ROOM_IP:-}"
  # DHCP may have moved this machine: the room must listen on an address it still has
  if [ -z "$ip" ] || ! ip -4 -o addr show | grep -q " $ip/"; then
    [ -z "$ip" ] || echo "warning: ROOM_IP $ip is no longer this machine's address; using $(lan_ip)" >&2
    ip="$(lan_ip)"
  fi
  [ -n "$ip" ] || { echo "warning: no LAN address for the rehearsal room; set ROOM_IP in config.env" >&2; return 0; }
  if port_busy 18250 "$ip" || port_busy 1935 "$ip"; then
    echo "warning: port 18250 or 1935 on $ip is taken (another rehearsal room?); this one is not started" >&2
    return 0
  fi
  (cd services/rehearsal && ROOM_IP="$ip" AVATAR_URL="http://127.0.0.1:$PORT" exec node server.mjs) &
  rehearsal_pid=$!
  echo "rehearsal room: http://$ip:18250 (OBS server rtmp://$ip:1935/live)"
}

# wait_for URL PID SECONDS: the URL answers, or fail when the process dies or time runs out
wait_for() {
  local i
  for ((i = 0; i < $3 * 2; i++)); do
    kill -0 "$2" 2>/dev/null || { echo "process $2 exited while starting $1 (see the output above)" >&2; return 1; }
    up "$1" && return 0
    sleep 0.5
  done
  echo "timed out waiting for $1" >&2
  return 1
}

setup_mps() {
  # CUDA MPS lets VoxCPM, Ditto and RIFE share the GPU at once instead of taking turns. Measured on
  # an RTX 4090: Ditto 46.6 -> 28.7 ms a frame while VoxCPM speaks (budget 40 ms); without it speech
  # stutters. A private daemon (own pipe directory), so other programs on the GPU are not affected.
  if [ "${TUQU_AVATAR_MPS:-1}" != 0 ] && command -v nvidia-cuda-mps-control >/dev/null; then
    # The pipe directory holds Unix sockets, whose paths may not exceed about 108 bytes: under a
    # deep install directory the daemon cannot start, so the pipes go in a short directory.
    local pipe="$ROOT/data/mps/pipe"
    if [ $((${#pipe} + 20)) -gt 100 ]; then pipe="${XDG_RUNTIME_DIR:-/tmp}/tuqu-avatar-mps-$PORT"; fi
    export CUDA_MPS_PIPE_DIRECTORY="$pipe" CUDA_MPS_LOG_DIRECTORY="$ROOT/data/mps/log"
    mkdir -p "$CUDA_MPS_PIPE_DIRECTORY" "$CUDA_MPS_LOG_DIRECTORY"
    if ! echo get_server_list | nvidia-cuda-mps-control >/dev/null 2>&1; then
      # WSL2 (/dev/dxg) does not support starting a CUDA MPS server; leaving CUDA_MPS_PIPE_DIRECTORY
      # set to an unbacked control daemon breaks CUDA initialization in PyTorch/TensorRT. Without MPS,
      # serialize TTS synthesis before Ditto lip-sync and use CPU crossfades instead of a third RIFE
      # GPU process so WDDM never thrashes VRAM across concurrent CUDA processes.
      if [ -e /dev/dxg ] && [ "${TUQU_AVATAR_MPS:-}" != 1 ]; then
        unset CUDA_MPS_PIPE_DIRECTORY CUDA_MPS_LOG_DIRECTORY
        export TUQU_SERIALIZE_GPU="${TUQU_SERIALIZE_GPU:-1}"
        export MOTION_TRANSITION="${MOTION_TRANSITION:-crossfade}"
      elif nvidia-cuda-mps-control -d; then
        mps_started=1
      else
        echo "warning: CUDA MPS did not start (see $CUDA_MPS_LOG_DIRECTORY/control.log); continuing without it, so speech may stutter" >&2
        unset CUDA_MPS_PIPE_DIRECTORY CUDA_MPS_LOG_DIRECTORY
      fi
    fi
  fi
}

voice() {
  export VOXCPM_VOICES_DIR="$ROOT/data/voices"
  export VOXCPM_STABLE_VOICE="${VOXCPM_STABLE_VOICE:-1}"
  exec "$SERVICES_PY" services/voxcpm/app.py --host 127.0.0.1 --port "$VOXCPM_PORT"
}

serve() {
  [ -x "$BIN" ] || die "missing $BIN: run scripts/install.sh (a debug build is too slow for live video)"
  # Pi is a Node script; services started outside a login shell do not see nvm's PATH
  [ -n "${NODE_BIN_DIR:-}" ] && export PATH="$NODE_BIN_DIR:$PATH"
  [ -n "${DITTO_HOME:-}" ] && export DITTO_HOME
  mkdir -p "$ROOT/data/voices" "$LOG_DIR"

  local pids=() mps_started=0
  rehearsal_pid=''
  cleanup() {
    [ ${#pids[@]} -gt 0 ] && kill "${pids[@]}" 2>/dev/null || :
    [ -z "$rehearsal_pid" ] || kill "$rehearsal_pid" 2>/dev/null || :
    wait 2>/dev/null || :
    if [ "$mps_started" = 1 ]; then echo quit | nvidia-cuda-mps-control >/dev/null 2>&1 || :; fi
  }
  trap cleanup EXIT
  trap 'exit 0' INT TERM

  setup_mps
  if [ -e /dev/dxg ] || grep -qi microsoft /proc/version 2>/dev/null; then
    local mem_kb
    mem_kb="$(awk '/^MemTotal:/ {print $2}' /proc/meminfo 2>/dev/null || echo 0)"
    if [ "${mem_kb:-0}" -gt 0 ] && [ "$mem_kb" -lt 10000000 ]; then
      echo "warning: WSL2 has only $(((mem_kb + 524288) / 1048576)) GB RAM visible; consider raising [wsl2] memory=12GB and swap=8GB in Windows %USERPROFILE%\\.wslconfig" >&2
    fi
  fi
  echo "==> starting Tuqu Avatar (main console will be at http://127.0.0.1:$PORT/console.html)"
  local voxcpm_pid='' stt_pid=''
  [ -n "${STT_URL:-}" ] || export STT_URL="http://127.0.0.1:$STT_PORT"
  if [ -z "${VOXCPM_URL:-}" ]; then
    export VOXCPM_URL="http://127.0.0.1:$VOXCPM_PORT"
    if up "$VOXCPM_URL/api/voices"; then
      echo "speech: using the VoxCPM already on port $VOXCPM_PORT"
    else
      port_busy "$VOXCPM_PORT" && die "port $VOXCPM_PORT is taken by something that is not VoxCPM: set VOXCPM_PORT in config.env"
      [ -x "$SERVICES_PY" ] || die "speech is not installed: run scripts/install.sh services"
      TUQU_INTERNAL_SERVICE=1 TUQU_CONSOLE_URL="http://127.0.0.1:$PORT/console.html" voice &
      voxcpm_pid=$!; pids+=("$voxcpm_pid")
    fi
  fi
  if up "$STT_URL/health"; then
    echo "listening: using the STT already on port $STT_PORT"
  elif [ "$STT_URL" = "http://127.0.0.1:$STT_PORT" ]; then
    port_busy "$STT_PORT" && die "port $STT_PORT is taken by something that is not STT: set STT_PORT in config.env"
    [ -x "$STT_PY" ] || die "listening is not installed: run scripts/install.sh services"
    (cd services/stt && TUQU_INTERNAL_SERVICE=1 exec "$STT_PY" -W ignore app.py --host 127.0.0.1 --port "$STT_PORT") &
    stt_pid=$!; pids+=("$stt_pid")
  fi
  # VoxCPM's HTTP server answers /api/voices right away (models load lazily); bring the main
  # console up before waiting on multi-GB first-run model downloads so 18230 is reachable at once.
  [ -z "$voxcpm_pid" ] || wait_for "$VOXCPM_URL/api/voices" "$voxcpm_pid" 120

  port_busy "$PORT" && die "port $PORT is already in use: stop the other program or set TUQU_AVATAR_PORT in config.env"
  setup_tls
  "$BIN" --repo-dir "$ROOT" --host "$HOST" --listenport "$PORT" "${TLS_ARGS[@]}" &
  local rust_pid=$!; pids+=("$rust_pid")
  wait_for "$HEALTH" "$rust_pid" 60
  printf '\n\033[1;32m==> ready: http://127.0.0.1:%s/console.html\033[0m\n' "$PORT"
  if [ "${HTTPS_PORT:-0}" -gt 0 ] && [ -n "${TLS_LAN_IP:-}" ]; then
    printf '    mobile (camera/mic HTTPS): https://%s:%s/live.html  (iOS cert: http://%s:%s/tls/cert.crt)\n' "$TLS_LAN_IP" "$HTTPS_PORT" "$TLS_LAN_IP" "$PORT"
  fi
  printf '    (ports %s / %s are internal speech services; open port %s above)\n\n' "$VOXCPM_PORT" "$STT_PORT" "$PORT"
  start_rehearsal

  if [ -n "$stt_pid" ] && ! up "$STT_URL/health"; then
    echo "listening: preparing SenseVoice model (first start downloads ~1 GB)..."
    wait_for "$STT_URL/health" "$stt_pid" 1800
    echo "listening: ready"
  fi

  # VoxCPM loads its model on the first sentence (and downloads ~4.7 GB on first start): do it now, not live
  if [ -n "$voxcpm_pid" ]; then
    echo "speech: warming up VoxCPM2 model (first start downloads ~4.7 GB, please wait)..."
    curl -fsS -o /dev/null --max-time 1800 -X POST "$VOXCPM_URL/api/voice-design" \
      --data-urlencode "text=你好" --data-urlencode "description=年轻女性" &&
      echo "speech: warmed up — open http://127.0.0.1:$PORT/console.html" || echo "warning: speech warm-up failed" >&2
  fi
  wait -n "${pids[@]}"
  echo "a process exited; stopping the rest" >&2
  exit 1
}

running_pid() {
  [ -f "$PID_FILE" ] || return 1
  local pid
  pid="$(cat "$PID_FILE")"
  kill -0 "$pid" 2>/dev/null && printf '%s' "$pid"
}

start() {
  if pid="$(running_pid)"; then echo "already running (pid $pid)"; return; fi
  mkdir -p "$LOG_DIR"
  # its own session, so stop can end the whole process group
  setsid nohup "$0" -f >>"$LOG_DIR/run.log" 2>&1 < /dev/null &
  echo $! >"$PID_FILE"
  echo "starting (log: $LOG_DIR/run.log); the first start downloads models"
  local i
  for ((i = 0; i < 3600; i++)); do
    up "$HEALTH" && { echo "ready: http://127.0.0.1:$PORT/console.html"; return; }
    kill -0 "$(cat "$PID_FILE")" 2>/dev/null || { tail -n 30 "$LOG_DIR/run.log" >&2; die "it stopped while starting"; }
    sleep 1
  done
  die "not ready after an hour: see $LOG_DIR/run.log"
}

stop() {
  local pid
  if ! pid="$(running_pid)"; then echo "not running"; rm -f "$PID_FILE"; return; fi
  kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid"
  for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
  kill -0 "$pid" 2>/dev/null && kill -KILL -- "-$pid" 2>/dev/null || :
  rm -f "$PID_FILE"
  echo "stopped"
}

case "${1:--f}" in
  voice) setup_mps; voice ;;
  -f|--foreground) serve ;;
  start) start ;;
  stop) stop ;;
  restart) stop; start ;;
  status)
    if pid="$(running_pid)"; then echo "running (pid $pid)"; else echo "not running"; fi
    up "$HEALTH" && echo "healthy: http://127.0.0.1:$PORT/console.html" || echo "runtime not answering on port $PORT"
    ;;
  logs) tail -n "${2:-100}" "$LOG_DIR/run.log" ;;
  *) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac

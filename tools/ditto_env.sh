#!/usr/bin/env bash
# Run a command in Ditto's venv (made by tools/setup_ditto.sh). TensorRT 8.6 needs cuDNN 8, which
# lives beside the venv so it does not replace torch's cuDNN 9.
# DITTO_HOME comes from the environment, else config.env (as run.sh reads it), else .ditto/.
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ -z "${DITTO_HOME:-}" ] && [ -f "$ROOT/config.env" ]; then
  DITTO_HOME="$(set -a; . "$ROOT/config.env"; printf '%s' "${DITTO_HOME:-}")"
fi
if [ -z "${DITTO_STEPS:-}" ] && [ -f "$ROOT/config.env" ]; then
  DITTO_STEPS="$(set -a; . "$ROOT/config.env"; printf '%s' "${DITTO_STEPS:-}")"
fi
[ -z "${DITTO_STEPS:-}" ] || export DITTO_STEPS
DITTO_HOME="${DITTO_HOME:-$ROOT/.ditto}"
[ -x "$DITTO_HOME/.venv/bin/python" ] ||
  { echo "Ditto is not set up in $DITTO_HOME: run tools/setup_ditto.sh (or set DITTO_HOME in config.env)" >&2; exit 1; }
export DITTO_ROOT="${DITTO_ROOT:-$DITTO_HOME/ditto-talkinghead}"
if [ -d /usr/lib/wsl/lib ]; then
  case ":${LD_LIBRARY_PATH:-}:" in
    *:/usr/lib/wsl/lib:*) ;;
    *) LD_LIBRARY_PATH="/usr/lib/wsl/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ;;
  esac
fi
export LD_LIBRARY_PATH="$DITTO_HOME/cudnn8/nvidia/cudnn/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export PATH="$DITTO_HOME/.venv/bin:$PATH"
exec "$@"

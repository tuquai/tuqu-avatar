#!/usr/bin/env bash
# Install the project-local Pi CLI (tools/pi) that the backend uses by default.
# It serves only this project and never touches a global `pi`. Needs Node >= 22.19.0 and npm.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/../tools/pi"
if [ -f package-lock.json ]; then npm ci --no-audit --no-fund; else npm install --no-audit --no-fund; fi
./node_modules/.bin/pi --version

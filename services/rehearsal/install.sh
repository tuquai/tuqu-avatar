#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")"
npm ci --ignore-scripts --no-fund --no-audit
mkdir -p ../../data/rehearsal/bin
cd ../../data/rehearsal/bin
curl -fLsS https://github.com/bluenviron/mediamtx/releases/download/v1.22.1/mediamtx_v1.22.1_linux_amd64.tar.gz -o mediamtx.tar.gz
echo '654fefeaefacec7af6b439ab918cddef24189111a50a6df23ee29aa0c0c31d13  mediamtx.tar.gz' | sha256sum -c -
tar -xzf mediamtx.tar.gz mediamtx LICENSE

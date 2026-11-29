#!/usr/bin/env bash
# Build a Debian package locally. Requires cargo-deb.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release
cargo deb -p webcam2rtsp
ls -l target/debian/webcam2rtsp_*.deb

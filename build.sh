#!/usr/bin/env bash
set -euo pipefail

echo "[1/4] Checking on-chain perp program (host)"
(cd program && cargo check --lib)

echo "[2/4] Checking upgrade-authority guard (host)"
(cd guard && cargo check --lib)

echo "[3/4] Building QUIC TPU sender (txsend)"
(cd txsend && cargo check)

echo "[4/4] Building self-healing watchdog"
(cd watchdog && cargo build --release)

echo "Build complete."

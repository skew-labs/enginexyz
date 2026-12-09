#!/usr/bin/env bash
set -euo pipefail

echo "[1/4] Checking on-chain perp program (host)"
(cd program && cargo check --lib)

echo "[2/4] Checking upgrade-authority guard (host)"
(cd guard && cargo check --lib)

echo "[3/4] Building QUIC TPU sender (txsend)"
(cd txsend && cargo check)

echo "[4/4] Checking direct-transport Rust keeper (solator-keeper)"
(cd services/solator-keeper && cargo check)

echo "Build complete."

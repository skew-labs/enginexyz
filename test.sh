#!/usr/bin/env bash
set -euo pipefail

echo "[1/3] Syntax-checking Python SDK"
python3 -m py_compile sdk/py/*.py

echo "[2/3] Running Rust keeper & API unit tests"
(cd services/solator-keeper && cargo test)
(cd services/solator-api && cargo test)

echo "[3/3] Checking LiteSVM integration suite"
(cd program-tests && cargo test --no-run)

echo "All checks passed."

#!/usr/bin/env bash
set -euo pipefail

echo "[1/3] Running watchdog unit tests"
(cd watchdog && cargo test)

echo "[2/3] Syntax-checking Python aggregator, TradFi engine, and keeper"
python3 -m py_compile aggregator/*.py engine/*.py keeper/*.py

echo "[3/3] Checking LiteSVM integration suite"
(cd program-tests && cargo test --no-run)

echo "All checks passed."

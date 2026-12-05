#!/bin/bash
export HOME=/data/et/home RUSTUP_HOME=/data/et/home/rustup CARGO_HOME=/data/et/home/cargo PATH=/data/et/home/cargo/bin:/data/et/home/.local/share/solana/install/active_release/bin:$PATH
mkdir -p /data/et/e2e; cd /data/et/everytick

rm -rf /data/et/bb; mkdir /data/et/bb; cp -r program perp-core /data/et/bb/; rm -rf /data/et/bb/program/target
sed -i 's/^pub const TIMELOCK_SLOTS: u64 = 216000;/pub const TIMELOCK_SLOTS: u64 = 1;/' /data/et/bb/perp-core/src/spec.rs
(cd /data/et/bb/program && cargo-build-sbf 2>&1 | grep -E "^error|Finished" | cut -c1-120)
PID=$(solana-keygen pubkey /data/et/fastbook/target/deploy/fastbook-keypair.json)
systemctl stop et-val 2>/dev/null; sleep 2; systemctl reset-failed et-val 2>/dev/null
systemd-run --unit=et-val --working-directory=/data/et --setenv=HOME=/data/et/home /data/et/home/.local/share/solana/install/active_release/bin/solana-test-validator --ledger /data/et/ledger --reset --quiet --limit-ledger-size 500000 --bpf-program $PID /data/et/bb/program/target/deploy/perp_program.so >/dev/null 2>&1
for i in $(seq 1 30); do solana -ul cluster-version >/dev/null 2>&1 && break; sleep 1; done; sleep 2; solana -ul airdrop 5000 >/dev/null 2>&1
timeout 400 python3 /data/et/e2e/e2e.py $PID $HOME/.config/solana/id.json > /data/et/e2e/out.log 2>&1; echo "e2e exit $?"
tail -3 /data/et/e2e/out.log | cut -c1-3000; echo ---; grep -vE "scan markets" /data/et/e2e/crank.log | tail -25 | cut -c1-220

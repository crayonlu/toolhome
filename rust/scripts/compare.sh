#!/usr/bin/env bash
# apples-to-apples performance comparison: same fixture shape, same machine.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ITERATIONS="${ITERATIONS:-200}"

echo "=== TypeScript (optimised, Node 24) ==="
cd "$ROOT"
export PATH="$HOME/.nvm/versions/node/v24.22.3/bin:$PATH"
for mode in full compact; do
  npm run bench -- --mode "$mode" --servers 17 --tools 40 --iterations "$ITERATIONS" --label "compare-ts-$mode" 2>/dev/null | tail -n +5
done

echo
echo "=== Rust (release) ==="
cd "$ROOT/rust"
for mode in full compact; do
  cargo run --release -q -p toolhome-bench --bin bench-gateway -- \
    --mode "$mode" --servers 17 --tools 40 --iterations "$ITERATIONS" --warmup 30 2>/dev/null
done

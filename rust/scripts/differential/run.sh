#!/usr/bin/env bash
# Differential testing: run the TypeScript and Rust servers against copies of
# the same production-shaped SQLite snapshot and diff every captured response.
# Both the full and the compact exposure modes are compared, so the compact
# search/exec contract (schemas included) is covered too.
#
# Usage: rust/scripts/differential/run.sh [--mcp-only] [--keep]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
HERE="$ROOT/rust/scripts/differential"
NODE="$HOME/.nvm/versions/node/v24.22.3/bin/node"
[ -x "$NODE" ] || NODE="$(command -v node)"

PORT="${PORT:-3349}"
CONTROL_KEY="tch_ctl_differential-control-key-000000000000000001"
MASTER_KEY="diff-master-encryption-key-0000000000000000000001"
SNAPSHOT="$ROOT/rust/fixtures/differential/snapshot.sqlite"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/toolhome-diff-XXXXXX")"
trap '[ "${KEEP:-}" = 1 ] || rm -rf "$WORK"' EXIT

# 1. Build the fixture snapshot (skip if present and SEED=0).
if [ "${SEED:-1}" = 1 ] || [ ! -f "$SNAPSHOT" ]; then
  echo "== seeding fixture snapshot =="
  (cd "$ROOT" && "$NODE" "$HERE/seed.mjs" "$SNAPSHOT")
fi

# 2. Build the Rust server if needed.
if [ "${BUILD:-1}" = 1 ]; then
  echo "== building Rust server (release) =="
  cargo build --release --manifest-path "$ROOT/rust/Cargo.toml" -p toolhome-server >/dev/null
fi
RUST_BIN="$ROOT/rust/target/release/toolhome-server"

# Both servers serve the same built console, so the static paths are comparable.
WEB_DIR="$WORK/web"
mkdir -p "$WEB_DIR/assets"
printf '<html><body>console fixture</body></html>' >"$WEB_DIR/index.html"
printf 'console.log("fixture")\n' >"$WEB_DIR/assets/app.js"

run_server() {
  local impl="$1" datadir="$2" logfile="$3" mode="$4"
  local bin
  if [ "$impl" = "ts" ]; then
    bin=("$NODE" "$ROOT/dist/server/main.js")
  else
    bin=("$RUST_BIN" serve)
  fi
  TOOLHOME_HOST=127.0.0.1 \
  TOOLHOME_PORT="$PORT" \
  TOOLHOME_PUBLIC_URL="http://127.0.0.1:$PORT" \
  TOOLHOME_DATA_DIR="$datadir" \
  TOOLHOME_MASTER_KEY="$MASTER_KEY" \
  TOOLHOME_BOOTSTRAP_CONTROL_KEY="$CONTROL_KEY" \
  TOOLHOME_LOG_LEVEL=error \
  TOOLHOME_WEB_DIR="$WEB_DIR" \
  TOOLHOME_MCP_TOOL_MODE="$mode" \
    "${bin[@]}" >"$logfile" 2>&1 &
  echo $!
}

wait_ready() {
  local impl="$1"
  for _ in $(seq 1 60); do
    if "$NODE" -e "fetch('http://127.0.0.1:$PORT/api/v1/overview',{headers:{authorization:'Bearer $CONTROL_KEY'}}).then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))" 2>/dev/null; then
      return 0
    fi
    sleep 0.5
  done
  echo "$impl server failed to become ready" >&2
  return 1
}

capture() {
  local impl="$1" out="$2"
  "$NODE" "$HERE/driver.mjs" "http://127.0.0.1:$PORT" "$CONTROL_KEY" "$out"
}

compare() {
  local ts_file="$1" rs_file="$2" label="$3"
  if "$NODE" -e '
const fs = require("fs");
const ts = JSON.parse(fs.readFileSync(process.argv[1], "utf8"));
const rs = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
let diffs = 0;
const byName = new Map(rs.map((r) => [r.name, r]));
for (const t of ts) {
  const r = byName.get(t.name);
  if (!r) { console.log("MISSING IN RUST:", t.name); diffs++; continue; }
  const sameStatus = t.status === r.status;
  const canonical = (value) => {
    if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
    if (value && typeof value === "object") {
      return `{${Object.keys(value)
        .sort()
        .map((key) => `${JSON.stringify(key)}:${canonical(value[key])}`)
        .join(",")}}`;
    }
    return JSON.stringify(value);
  };
  const sameBody = canonical(t.body) === canonical(r.body);
  if (sameStatus && sameBody) continue;
  diffs++;
  console.log(`\n=== ${t.name} (${t.method} ${t.path})`);
  if (!sameStatus) console.log(`  status: ts=${t.status} rs=${r.status}`);
  if (!sameBody) {
    const a = JSON.stringify(t.body, null, 2).split("\n");
    const b = JSON.stringify(r.body, null, 2).split("\n");
    console.log("  --- ts ---"); for (const l of a.slice(0, 30)) console.log("  " + l);
    console.log("  --- rs ---"); for (const l of b.slice(0, 30)) console.log("  " + l);
  }
}
for (const r of rs) if (!ts.some((t) => t.name === r.name)) { console.log("EXTRA IN RUST:", r.name); diffs++; }
console.log(`\n[${process.argv[3]}] ${diffs ? diffs + " DIFFERENCES" : "ALL " + ts.length + " REQUESTS MATCH"}`);
process.exit(diffs ? 1 : 0);
' "$ts_file" "$rs_file" "$label"; then
    return 0
  fi
  return 1
}

STATUS=0
for MODE in full compact; do
  if [ -f "$ROOT/dist/server/main.js" ]; then
    echo "== $MODE: TypeScript run =="
    TS_DIR="$WORK/ts-$MODE-data"; mkdir -p "$TS_DIR"; cp "$SNAPSHOT" "$TS_DIR/toolhome.sqlite"
    TS_PID=$(run_server ts "$TS_DIR" "$WORK/ts-$MODE.log" "$MODE")
    wait_ready ts || { cat "$WORK/ts-$MODE.log" >&2; exit 1; }
    capture ts "$WORK/ts-$MODE.json"
    kill "$TS_PID" 2>/dev/null || true
    wait "$TS_PID" 2>/dev/null || true
  else
    # `main` is Rust-only; compare against the recording taken from the
    # archived TypeScript server at rust/fixtures/differential/ts-baseline-*.
    echo "== $MODE: TypeScript baseline =="
    cp "$ROOT/rust/fixtures/differential/ts-baseline-$MODE.json" "$WORK/ts-$MODE.json"
  fi

  echo "== $MODE: Rust run =="
  RS_DIR="$WORK/rs-$MODE-data"; mkdir -p "$RS_DIR"; cp "$SNAPSHOT" "$RS_DIR/toolhome.sqlite"
  RS_PID=$(run_server rs "$RS_DIR" "$WORK/rs-$MODE.log" "$MODE")
  wait_ready rs || { cat "$WORK/rs-$MODE.log" >&2; exit 1; }
  capture rs "$WORK/rs-$MODE.json"
  kill "$RS_PID" 2>/dev/null || true
  wait "$RS_PID" 2>/dev/null || true

  echo "== $MODE: diffing =="
  compare "$WORK/ts-$MODE.json" "$WORK/rs-$MODE.json" "$MODE" || STATUS=1
done

if [ "$STATUS" = 0 ]; then
  echo "differential: PASS"
  exit 0
else
  echo "differential: FAIL (captures kept in $WORK)"
  KEEP=1
  exit 1
fi

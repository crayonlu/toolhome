#!/usr/bin/env bash
# Differential testing: run the TypeScript and Rust servers against copies of
# the same production-shaped SQLite snapshot and diff every captured response.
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
  local impl="$1" datadir="$2" logfile="$3"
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
  local impl="$1"
  "$NODE" "$HERE/driver.mjs" "http://127.0.0.1:$PORT" "$CONTROL_KEY" "$WORK/$impl.json"
}

echo "== TypeScript run =="
TS_DIR="$WORK/ts-data"; mkdir -p "$TS_DIR"; cp "$SNAPSHOT" "$TS_DIR/toolhome.sqlite"
TS_PID=$(run_server ts "$TS_DIR" "$WORK/ts.log")
wait_ready ts || { cat "$WORK/ts.log" >&2; exit 1; }
capture ts
kill "$TS_PID" 2>/dev/null || true
wait "$TS_PID" 2>/dev/null || true

echo "== Rust run =="
RS_DIR="$WORK/rs-data"; mkdir -p "$RS_DIR"; cp "$SNAPSHOT" "$RS_DIR/toolhome.sqlite"
RS_PID=$(run_server rs "$RS_DIR" "$WORK/rs.log")
wait_ready rs || { cat "$WORK/rs.log" >&2; exit 1; }
capture rs
kill "$RS_PID" 2>/dev/null || true
wait "$RS_PID" 2>/dev/null || true

echo "== diffing =="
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
console.log(`\n${diffs ? diffs + " DIFFERENCES" : "ALL " + ts.length + " REQUESTS MATCH"}`);
process.exit(diffs ? 1 : 0);
' "$WORK/ts.json" "$WORK/rs.json"; then
  echo "differential: PASS"
  exit 0
else
  echo "differential: FAIL (captures kept in $WORK)"
  KEEP=1
  exit 1
fi

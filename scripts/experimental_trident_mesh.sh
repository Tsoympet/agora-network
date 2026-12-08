#!/usr/bin/env bash
# Local Experimental Trident mesh — generated keys, not ceremony-final.
#
# Uses docs/genesis/trident.experimental.public-testnet.json.
# Does not touch frozen v2 datadirs or agora-trident-testnet-1 ceremony keys.
#
# M1 path (closes milestone): default-features RandomX + RocksDB.
#   ./scripts/experimental_trident_mesh.sh build
#   ./scripts/experimental_trident_mesh.sh smoke-all
#
# SHA-256 / --no-default-features is a lab fallback only and does NOT close M1.
# Set AGORA_ALLOW_SHA256_FALLBACK=1 to opt into that path explicitly.
#
# Manual steps:
#   ./scripts/experimental_trident_mesh.sh wipe
#   ./scripts/experimental_trident_mesh.sh seeder
#   ./scripts/experimental_trident_mesh.sh node-a
#   ./scripts/experimental_trident_mesh.sh node-b
#   ./scripts/experimental_trident_mesh.sh wait-peers
#   ./scripts/experimental_trident_mesh.sh smoke-tx
#   ./scripts/experimental_trident_mesh.sh smoke-accounts
#   ./scripts/experimental_trident_mesh.sh smoke-ibd
#   ./scripts/experimental_trident_mesh.sh smoke-accounts-confirm
#   ./scripts/experimental_trident_mesh.sh smoke-finality
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

ARTIFACT="${AGORA_TRIDENT_GENESIS_FILE:-$ROOT/docs/genesis/trident.experimental.public-testnet.json}"
DATA_A="${AGORA_DATA_A:-$ROOT/data/experimental-trident-a}"
DATA_B="${AGORA_DATA_B:-$ROOT/data/experimental-trident-b}"
RPC_A="${AGORA_RPC_A:-http://127.0.0.1:8555/rpc}"
RPC_B="${AGORA_RPC_B:-http://127.0.0.1:8556/rpc}"
SEEDER_URL="${AGORA_DNS_SEEDER:-http://127.0.0.1:18082}"
SEEDER_BIND="${AGORA_SEEDER_BIND:-127.0.0.1:18082}"
LISTEN_A="${AGORA_LISTEN_A:-/ip4/127.0.0.1/tcp/16121}"
LISTEN_B="${AGORA_LISTEN_B:-/ip4/127.0.0.1/tcp/16122}"
SMOKE_TIMEOUT_SECS="${AGORA_SMOKE_TIMEOUT_SECS:-300}"
# Artifact pow_work_threshold is 8; mine past that so dual-PoS can finalize.
DEFAULT_IBD_BLOCKS="$(python3 - "$ARTIFACT" <<'PY'
import json, sys
path = sys.argv[1]
try:
    art = json.load(open(path))
    thr = int((art.get("finality") or {}).get("pow_work_threshold") or 8)
except Exception:
    thr = 8
print(max(thr + 2, 10))
PY
)"
SMOKE_IBD_BLOCKS="${AGORA_SMOKE_IBD_BLOCKS:-$DEFAULT_IBD_BLOCKS}"
# Experimental generated TLT allocation (secret 0xa3 repeating).
TLT_MINER="agoratest1e2eqe8pw7w094srjmulracnh7qn8xz9k4z8234"
ALLOW_SHA256_FALLBACK="${AGORA_ALLOW_SHA256_FALLBACK:-0}"
LOG_DIR="${AGORA_MESH_LOG_DIR:-$ROOT/data/experimental-trident-logs}"

run_bin() {
  local pkg="$1"
  local bin="$ROOT/target/debug/$pkg"
  if [[ -x "$bin" ]]; then
    echo "exec $bin"
    exec "$bin"
  fi
  echo "error: missing $bin — run: ./scripts/experimental_trident_mesh.sh build" >&2
  exit 1
}

run_bin_fg() {
  local pkg="$1"
  local bin="$ROOT/target/debug/$pkg"
  if [[ -x "$bin" ]]; then
    echo "run $bin"
    "$bin"
    return $?
  fi
  echo "error: missing $bin — run: ./scripts/experimental_trident_mesh.sh build" >&2
  return 1
}

export_experimental() {
  unset AGORA_GENESIS_FILE || true
  export AGORA_GENESIS_FILE=""
  export AGORA_TRIDENT_GENESIS_FILE="$ARTIFACT"
  export AGORA_NETWORK=testnet
  export AGORA_MINER_ADDRESS="${AGORA_MINER_ADDRESS:-$TLT_MINER}"
  export AGORA_MIN_RELAY_FEE="${AGORA_MIN_RELAY_FEE:-1}"
}

rpc_call() {
  local url="$1"
  local method="$2"
  curl -sS --connect-timeout 2 "$url" \
    -H 'content-type: application/json' \
    -d "{\"id\":1,\"method\":\"${method}\",\"params\":[]}" 2>/dev/null
}

tips_fingerprint() {
  local body
  body="$(rpc_call "$1" "agora_getDagTips")" || return 1
  python3 - "$body" <<'PY'
import json, sys
data = json.loads(sys.argv[1])
tips = data.get("result") or []
print(",".join(sorted(tips)))
PY
}

require_health() {
  local url="$1"
  local name="$2"
  local health
  health="$(curl -sS --connect-timeout 2 "${url%/rpc}/health" 2>/dev/null || true)"
  if [[ "$health" != *ok* ]]; then
    echo "error: $name not healthy at ${url%/rpc}/health" >&2
    return 1
  fi
}

require_npm() {
  if [[ ! -d "$ROOT/apps/shared/node_modules/@noble/secp256k1" ]]; then
    (cd "$ROOT/apps/shared" && npm install --silent)
  fi
}

assert_rocksdb_datadir() {
  local data="$1"
  local name="$2"
  if [[ -d "$data/portable" ]]; then
    if [[ "$ALLOW_SHA256_FALLBACK" == "1" ]]; then
      echo "warn: $name uses portable store (SHA-256 / --no-default-features); does not close M1"
      return 0
    fi
    echo "error: $name has portable/ datadir — rebuild with default features (rocksdb+randomx)" >&2
    return 1
  fi
  if [[ ! -f "$data/CURRENT" ]]; then
    echo "error: $name missing RocksDB CURRENT marker under $data" >&2
    return 1
  fi
  echo "rocksdb OK — $name"
}

assert_m1_backend() {
  require_health "$RPC_A" "node-a"
  assert_rocksdb_datadir "$DATA_A" "node-a"
  if [[ -d "$DATA_B" ]]; then
    require_health "$RPC_B" "node-b"
    assert_rocksdb_datadir "$DATA_B" "node-b"
  fi
  require_npm
  export AGORA_RPC_A="$RPC_A" AGORA_RPC_B="$RPC_B" AGORA_ALLOW_SHA256_FALLBACK="$ALLOW_SHA256_FALLBACK"
  node --experimental-strip-types "$ROOT/scripts/experimental_trident_smoke.mjs" assert-backend
}

wait_tips_converge() {
  local label="$1"
  local deadline=$((SECONDS + SMOKE_TIMEOUT_SECS))
  local after_a after_b
  after_a="$(tips_fingerprint "$RPC_A" || true)"
  if [[ -z "$after_a" ]]; then
    echo "error: could not read node-a tips during $label" >&2
    return 1
  fi
  echo "A tips ($label): $after_a"
  after_b=""
  while (( SECONDS < deadline )); do
    after_a="$(tips_fingerprint "$RPC_A" || true)"
    after_b="$(tips_fingerprint "$RPC_B" || true)"
    echo "  B tips: ${after_b:-?}  |  A tips: ${after_a:-?}"
    if [[ -n "$after_b" && -n "$after_a" && "$after_b" == "$after_a" ]]; then
      echo "$label OK — A and B tip sets match"
      return 0
    fi
    sleep 2
  done
  echo "error: timed out waiting for tip convergence ($label)" >&2
  echo "A=$after_a" >&2
  echo "B=${after_b:-}" >&2
  return 1
}

print_env() {
  cat <<EOF
Experimental Trident local mesh
───────────────────────────────
  artifact   = $ARTIFACT
  chain_id   = agora-trident-experimental-testnet-1
  node-a     DATA=$DATA_A  LISTEN=$LISTEN_A  RPC=$RPC_A
  node-b     DATA=$DATA_B  LISTEN=$LISTEN_B  RPC=$RPC_B
  seeder     $SEEDER_BIND
  ibd_blocks = $SMOKE_IBD_BLOCKS (pow_work_threshold-aware)
  AGORA_GENESIS_FILE is unset (v2 loader off)

M1 closing path:
  cargo build -p agora-node -p agora-dns-seeder -p agora-miner-sidecar
  (default features = rocksdb + randomx)
  ./scripts/experimental_trident_mesh.sh smoke-all

Lab-only fallback (does NOT close M1):
  cargo build -p agora-node --no-default-features -p agora-dns-seeder
  cargo build -p agora-miner-sidecar --no-default-features
  AGORA_ALLOW_SHA256_FALLBACK=1 ./scripts/experimental_trident_mesh.sh …

Honest limits:
  Not ceremony-final. Not Public testnet. Not mainnet.
EOF
}

build_default() {
  if [[ "$ALLOW_SHA256_FALLBACK" == "1" ]]; then
    echo "Building --no-default-features (lab fallback; does not close M1)"
    cargo build -p agora-node --no-default-features -p agora-dns-seeder
    cargo build -p agora-miner-sidecar --no-default-features
  else
    echo "Building default features (RandomX + RocksDB) for M1"
    export LIBCLANG_PATH="${LIBCLANG_PATH:-$(dirname "$(find /usr/lib -name 'libclang.so*' 2>/dev/null | head -1)")}"
    # RocksDB 8.10 (librocksdb-sys 0.16) omits <cstdint> on newer GCC.
    export CXXFLAGS="${CXXFLAGS:--include cstdint}"
    echo "LIBCLANG_PATH=${LIBCLANG_PATH:-unset} CXXFLAGS=$CXXFLAGS"
    cargo build -p agora-node -p agora-dns-seeder -p agora-miner-sidecar
  fi
  # Refuse a silent SHA-256 miner when M1 is claimed.
  if [[ "$ALLOW_SHA256_FALLBACK" != "1" ]]; then
    if strings "$ROOT/target/debug/agora-miner" 2>/dev/null | grep -q 'SHA-256 RandomX-fallback loop'; then
      if ! strings "$ROOT/target/debug/agora-miner" 2>/dev/null | grep -q 'agora-miner: RandomX loop'; then
        echo "error: agora-miner looks like SHA-256 fallback; rebuild with default features" >&2
        exit 1
      fi
    fi
  fi
  echo "build OK"
}

stop_mesh_pids() {
  local pidfile="$LOG_DIR/pids"
  if [[ -f "$pidfile" ]]; then
    while read -r pid; do
      if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
      fi
    done <"$pidfile"
    rm -f "$pidfile"
  fi
}

start_bg() {
  local name="$1"
  shift
  mkdir -p "$LOG_DIR"
  local log="$LOG_DIR/$name.log"
  "$@" >"$log" 2>&1 &
  local pid=$!
  echo "$pid" >>"$LOG_DIR/pids"
  echo "started $name pid=$pid log=$log"
}

peer_id_of() {
  local url="$1"
  rpc_call "$url" "agora_getNodeInfo" | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["peer_id"])'
}

smoke_all() {
  build_default
  stop_mesh_pids
  echo "Removing $DATA_A and $DATA_B"
  rm -rf "$DATA_A" "$DATA_B"
  mkdir -p "$LOG_DIR"
  : >"$LOG_DIR/pids"

  start_bg seeder "$0" seeder
  sleep 1
  start_bg node-a "$0" node-a

  local deadline=$((SECONDS + SMOKE_TIMEOUT_SECS))
  while (( SECONDS < deadline )); do
    if curl -sS --connect-timeout 1 "${RPC_A%/rpc}/health" 2>/dev/null | grep -q ok; then
      break
    fi
    sleep 1
  done
  require_health "$RPC_A" "node-a"
  local peer
  peer="$(peer_id_of "$RPC_A")"
  echo "node-a peer_id=$peer"
  # Dial the same multiaddr node-a bound (respects AGORA_LISTEN_A overrides).
  export AGORA_BOOTSTRAP="${LISTEN_A}/p2p/${peer}"
  start_bg node-b "$0" node-b
  unset AGORA_BOOTSTRAP || true

  "$0" wait-peers
  assert_m1_backend
  "$0" smoke-tx
  "$0" smoke-accounts
  "$0" smoke-ibd
  "$0" smoke-accounts-confirm
  "$0" smoke-finality
  echo
  echo "M1 Experimental mesh smoke GREEN (RandomX+RocksDB dual-PoS finalize)"
  echo "Maturity remains Experimental — not Public testnet."
  stop_mesh_pids
}

cmd="${1:-help}"
case "$cmd" in
  help|-h|--help|"")
    print_env
    ;;
  build)
    build_default
    ;;
  wipe)
    stop_mesh_pids || true
    echo "Removing $DATA_A and $DATA_B"
    rm -rf "$DATA_A" "$DATA_B"
    ;;
  seeder)
    export AGORA_SEEDER_BIND="$SEEDER_BIND"
    echo "DNS seeder on $SEEDER_BIND"
    run_bin agora-dns-seeder
    ;;
  node-a|a)
    export_experimental
    export AGORA_DATA="$DATA_A"
    export AGORA_LISTEN="$LISTEN_A"
    export AGORA_RPC_BIND="127.0.0.1:8555"
    export AGORA_DNS_SEEDER="$SEEDER_URL"
    export AGORA_SEEDER_REFRESH_SECS="${AGORA_SEEDER_REFRESH_SECS:-5}"
    export AGORA_RPC_ALLOW_FUND=0
    export AGORA_ARCHIVAL=1
    if [[ -z "${AGORA_BOOTSTRAP:-}" ]]; then
      unset AGORA_BOOTSTRAP || true
    fi
    echo "experimental node-a  data=$AGORA_DATA  listen=$AGORA_LISTEN"
    mkdir -p "$DATA_A"
    run_bin agora-node
    ;;
  node-b|b)
    export_experimental
    export AGORA_DATA="$DATA_B"
    export AGORA_LISTEN="$LISTEN_B"
    export AGORA_RPC_BIND="127.0.0.1:8556"
    export AGORA_DNS_SEEDER="$SEEDER_URL"
    export AGORA_SEEDER_REFRESH_SECS="${AGORA_SEEDER_REFRESH_SECS:-5}"
    export AGORA_RPC_ALLOW_FUND=0
    if [[ -z "${AGORA_BOOTSTRAP:-}" ]]; then
      unset AGORA_BOOTSTRAP || true
    fi
    echo "experimental node-b  data=$AGORA_DATA  listen=$AGORA_LISTEN bootstrap=${AGORA_BOOTSTRAP:-seeder}"
    mkdir -p "$DATA_B"
    run_bin agora-node
    ;;
  tips)
    echo "=== node-a ($RPC_A) ==="
    rpc_call "$RPC_A" "agora_getDagTips" || echo "(unreachable)"
    echo
    echo "=== node-b ($RPC_B) ==="
    rpc_call "$RPC_B" "agora_getDagTips" || echo "(unreachable)"
    echo
    echo "=== seeder ($SEEDER_URL/peers) ==="
    curl -sS --connect-timeout 2 "$SEEDER_URL/peers" 2>/dev/null || echo "(unreachable)"
    echo
    ;;
  wait-peers)
    echo "Waiting for experimental A+B healthy and seeder ≥2 peers (timeout ${SMOKE_TIMEOUT_SECS}s)"
    deadline=$((SECONDS + SMOKE_TIMEOUT_SECS))
    while (( SECONDS < deadline )); do
      ha=$(curl -sS --connect-timeout 1 "${RPC_A%/rpc}/health" 2>/dev/null || true)
      hb=$(curl -sS --connect-timeout 1 "${RPC_B%/rpc}/health" 2>/dev/null || true)
      peers=$(curl -sS --connect-timeout 1 "$SEEDER_URL/peers" 2>/dev/null || true)
      count=$(python3 -c 'import json,sys; print(len(json.loads(sys.argv[1])))' "$peers" 2>/dev/null || echo 0)
      echo "health_a=${ha:-?} health_b=${hb:-?} peer_count=$count"
      if [[ "$ha" == *ok* && "$hb" == *ok* && "$count" -ge 2 ]]; then
        echo "peers ready"
        exit 0
      fi
      sleep 2
    done
    echo "error: timed out waiting for peers" >&2
    exit 1
    ;;
  smoke-tx)
    assert_m1_backend
    export AGORA_RPC_A="$RPC_A"
    export AGORA_RPC_B="$RPC_B"
    export AGORA_SMOKE_TIMEOUT_SECS="$SMOKE_TIMEOUT_SECS"
    node --experimental-strip-types "$ROOT/scripts/experimental_trident_smoke.mjs" tx
    ;;
  smoke-accounts)
    assert_m1_backend
    export AGORA_RPC_A="$RPC_A"
    export AGORA_RPC_B="$RPC_B"
    export AGORA_SMOKE_TIMEOUT_SECS="$SMOKE_TIMEOUT_SECS"
    node --experimental-strip-types "$ROOT/scripts/experimental_trident_smoke.mjs" accounts
    ;;
  smoke-accounts-confirm)
    assert_m1_backend
    export AGORA_RPC_A="$RPC_A"
    export AGORA_RPC_B="$RPC_B"
    node --experimental-strip-types "$ROOT/scripts/experimental_trident_smoke.mjs" accounts-confirm
    ;;
  smoke-ibd)
    assert_m1_backend
    before_a="$(tips_fingerprint "$RPC_A")"
    echo "before A tips: $before_a"
    echo "Mining $SMOKE_IBD_BLOCKS Experimental RandomX block(s) on node-a…"
    export AGORA_RPC_URL="$RPC_A"
    export AGORA_MINE_MAX_BLOCKS="$SMOKE_IBD_BLOCKS"
    export AGORA_MINE_POLL_MS="${AGORA_MINE_POLL_MS:-200}"
    # Capture miner banner to refuse silent SHA-256 fallback on the M1 path.
    miner_log="$(mktemp)"
    set +e
    run_bin_fg agora-miner >"$miner_log" 2>&1
    miner_rc=$?
    set -e
    cat "$miner_log"
    if [[ "$ALLOW_SHA256_FALLBACK" != "1" ]] && grep -q 'SHA-256 RandomX-fallback' "$miner_log"; then
      rm -f "$miner_log"
      echo "error: miner used SHA-256 RandomX-fallback; rebuild with default features (does not close M1)" >&2
      exit 1
    fi
    if [[ "$ALLOW_SHA256_FALLBACK" != "1" ]] && ! grep -q 'RandomX loop' "$miner_log"; then
      rm -f "$miner_log"
      echo "error: miner did not print RandomX loop banner; rebuild with default features" >&2
      exit 1
    fi
    rm -f "$miner_log"
    if [[ "$miner_rc" -ne 0 ]]; then
      echo "error: miner exited $miner_rc" >&2
      exit "$miner_rc"
    fi
    deadline=$((SECONDS + SMOKE_TIMEOUT_SECS))
    after_a=""
    while (( SECONDS < deadline )); do
      after_a="$(tips_fingerprint "$RPC_A" || true)"
      if [[ -n "$after_a" && "$after_a" != "$before_a" ]]; then
        break
      fi
      sleep 1
    done
    if [[ -z "$after_a" || "$after_a" == "$before_a" ]]; then
      echo "error: node-a tips did not advance after mine" >&2
      exit 1
    fi
    echo "after A tips: $after_a"
    wait_tips_converge "Experimental IBD" || exit 1
    ;;
  smoke-finality)
    assert_m1_backend
    export AGORA_RPC_A="$RPC_A"
    export AGORA_RPC_B="$RPC_B"
    export AGORA_SMOKE_TIMEOUT_SECS="$SMOKE_TIMEOUT_SECS"
    node --experimental-strip-types "$ROOT/scripts/experimental_trident_smoke.mjs" finality
    ;;
  smoke-all|m1)
    smoke_all
    ;;
  stop)
    stop_mesh_pids
    echo "stopped background mesh pids"
    ;;
  *)
    echo "Unknown command: $cmd" >&2
    print_env
    exit 1
    ;;
esac

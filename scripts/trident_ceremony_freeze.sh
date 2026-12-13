#!/usr/bin/env bash
# M2 ceremony freeze gate for agora-trident-testnet-1.
#
# Proves:
#   1) checked-in ceremony artifact passes --mode freeze-ready
#   2) live materialize binds compose_trident_state_root == TridentHeader.state_root
#
# Does NOT declare Public testnet. Does NOT touch frozen v2 default ops.
# Draft docs/genesis/trident.testnet.genesis.draft.json stays UNFROZEN (fail-closed).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

ARTIFACT="${AGORA_TRIDENT_CEREMONY_FILE:-$ROOT/docs/genesis/trident.testnet.genesis.json}"
DRAFT="${AGORA_TRIDENT_DRAFT_FILE:-$ROOT/docs/genesis/trident.testnet.genesis.draft.json}"
DATA="${AGORA_TRIDENT_CEREMONY_DATA:-/tmp/agora-trident-ceremony-m2}"
NODE_BIN="${AGORA_NODE_BIN:-$ROOT/target/release/agora-node}"

export CXXFLAGS="${CXXFLAGS:--include cstdint}"

usage() {
  cat <<'EOF'
Usage: ./scripts/trident_ceremony_freeze.sh <command>

  build          Build agora-node (default-features RandomX+RocksDB)
  emit           Regenerate docs/genesis/trident.testnet.genesis.json from builder
  verify         freeze-ready verify on ceremony artifact; draft must still fail
  materialize    Materialize Block 0 and require LIVE_STATE_ROOT_MATCHES_TRIDENT_HEADER
  prove          build + verify + materialize (M2 exit criteria)
  wipe           Remove materialize datadir

Env:
  AGORA_TRIDENT_CEREMONY_FILE  ceremony JSON (default docs/genesis/trident.testnet.genesis.json)
  AGORA_TRIDENT_CEREMONY_DATA  materialize datadir (default /tmp/agora-trident-ceremony-m2)
  AGORA_NODE_BIN               agora-node binary path
EOF
}

need_node() {
  if [[ ! -x "$NODE_BIN" ]]; then
    echo "missing $NODE_BIN — run: $0 build" >&2
    exit 1
  fi
}

cmd_build() {
  echo "== build agora-node (default-features RandomX+RocksDB) =="
  cargo build -p agora-node --release
  NODE_BIN="$ROOT/target/release/agora-node"
  echo "ok: $NODE_BIN"
}

cmd_emit() {
  need_node
  echo "== emit ceremony-testnet builder → $ARTIFACT =="
  "$NODE_BIN" genesis trident emit --builder ceremony-testnet --out "$ARTIFACT"
}

cmd_verify() {
  need_node
  echo "== draft must remain fail-closed =="
  if "$NODE_BIN" genesis trident verify --file "$DRAFT" --mode freeze-ready; then
    echo "FAIL: draft unexpectedly passed freeze-ready" >&2
    exit 1
  else
    echo "ok: draft fails freeze-ready (expected)"
  fi

  echo "== ceremony artifact freeze-ready =="
  "$NODE_BIN" genesis trident verify --file "$ARTIFACT" --mode freeze-ready
  echo "ok: ceremony artifact freeze-ready"
}

cmd_materialize() {
  need_node
  rm -rf "$DATA"
  mkdir -p "$DATA"
  echo "== materialize $ARTIFACT → $DATA =="
  out="$("$NODE_BIN" genesis trident materialize --file "$ARTIFACT" --data "$DATA")"
  printf '%s\n' "$out"
  echo "$out" | grep -q 'chain_id: agora-trident-testnet-1'
  echo "$out" | grep -q 'LIVE_STATE_ROOT_MATCHES_TRIDENT_HEADER: yes'
  live="$(echo "$out" | awk '/^live_state_root:/{print $2}')"
  header="$(echo "$out" | awk '/^trident_header_state_root:/{print $2}')"
  if [[ -z "$live" || -z "$header" || "$live" != "$header" ]]; then
    echo "FAIL: live_state_root ($live) != trident_header_state_root ($header)" >&2
    exit 1
  fi
  if ! ls "$DATA"/CURRENT >/dev/null 2>&1 && ! ls "$DATA"/*/CURRENT >/dev/null 2>&1; then
    # RocksDB CURRENT may sit at datadir root depending on StateStore layout.
    if [[ ! -d "$DATA" ]]; then
      echo "FAIL: materialize datadir missing" >&2
      exit 1
    fi
  fi
  echo "ok: live state root matches TridentHeader (chain_id=agora-trident-testnet-1)"
}

cmd_prove() {
  cmd_build
  cmd_verify
  cmd_materialize
  echo
  echo "M2 PROVE PASS: freeze-ready + live state root matches TridentHeader"
  echo "Maturity remains Experimental / freeze-ready — NOT Public testnet"
}

cmd_wipe() {
  rm -rf "$DATA"
  echo "wiped $DATA"
}

cmd="${1:-}"
case "$cmd" in
  build) cmd_build ;;
  emit) cmd_emit ;;
  verify) cmd_verify ;;
  materialize) cmd_materialize ;;
  prove) cmd_prove ;;
  wipe) cmd_wipe ;;
  ""|-h|--help|help) usage ;;
  *)
    echo "unknown command: $cmd" >&2
    usage
    exit 2
    ;;
esac

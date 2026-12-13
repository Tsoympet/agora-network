# Trident Test Plan

**Maturity:** Scaffold. CI must stay green on every PR; do not merge on red.

## Unit

Multi-asset transfers; asset isolation; supply caps; fee calculation; OVL/DRC staking; delegation; unbonding; slashing; validator-set rotation; quorum calculation; finality certificates; governance authorization; treasury spending; grant milestone release; passport attestation verification; duplicate/replay rejection.

The execution-boundary suite must prove:

- only `NativeAssetId::OVL` is programmable;
- OVL execution remains routable and can debit only OVL state;
- DRC balances cannot fund OVL execution;
- generic/DRC deploy, call, VM, and execution RPC names are absent;
- an OVL execution JSON asset selector, DRC transfer call data, and unknown
  contract-like block lanes fail deserialization; and
- historical `eth_*` lab state is OVL-only and cannot read or spend DRC lab
  balances.

## Consensus

- PoW-only blocks remain unfinalized  
- OVL quorum without DRC → unfinalized  
- DRC quorum without OVL → unfinalized  
- Both PoS without required PoW → unfinalized  
- Full three-part condition finalizes  
- Equivocating validator detected  
- Finalized checkpoint not reverted under normal rules  
- Deterministic arrival-order behavior  
- Partition and recovery  
- Validator-set epoch transition  
- Reorg before finality; reject reorg beyond finality  

## Transaction acceptance

Fee-paying duplicate/conflicting siblings; exact duplicates; invalid missing inputs; duplicate inputs; cross-asset spends; reorg mempool resurrection; acceptance-aware explorer status; asset-aware fee attribution. Full structural validation even when conflict-lost.

## Persistence

Crash during block / finality / stake / treasury / grant milestone commit; restart recovery; snapshot export/import; migration repeatability; supply invariant after restart.

## Genesis freeze-readiness (offline)

The v3 verifier is **Scaffold** tooling. It validates a draft without blessing
it and separately provides a fail-closed freeze-readiness gate:

```bash
cargo run -p agora-node -- genesis trident verify \
  --file docs/genesis/trident.testnet.genesis.draft.json \
  --mode draft

! cargo run -p agora-node -- genesis trident verify \
  --file docs/genesis/trident.testnet.genesis.draft.json \
  --mode freeze-ready
```

The second command is expected to fail while the checked-in **draft** contains
human-owned `UNFROZEN`, zero, provisional, allocation, and validator-set
placeholders. CI must retain that fail-closed outcome on the draft. The M2
ceremony artifact must pass freeze-ready and live root match:

```bash
cargo run -p agora-node -- genesis trident verify \
  --file docs/genesis/trident.testnet.genesis.json \
  --mode freeze-ready

./scripts/trident_ceremony_freeze.sh prove
```

That gate materializes Block 0 and requires
`LIVE_STATE_ROOT_MATCHES_TRIDENT_HEADER: yes`. It does **not** declare Public
testnet readiness or change default docker-compose.

Block 0 store tests cover in-memory staging plus RocksDB reopen, tamper, and
no-partial-write cases for the candidate Meta envelope. Live materialization
tests (`block_zero_live`) cover `synthetic_freeze_ready_artifact()`, the
Experimental mesh artifact, and the ceremony `agora-trident-testnet-1`
artifact: they must write UTXO/account/validator/treasury state, require
`compose_trident_state_root` to equal the live `TridentHeader` state root, and
leave the checked-in draft failing freeze-ready / materialize. They must not
change v2 ignition identities.

## Integration

Miner proposes; OVL+DRC attest; checkpoint finalizes; wallet sends three assets;
OVL gas spend; DRC typed merchant/payment-state operations without VM routing;
governance after timelock; grant milestone payment; multi-node convergence.

### Experimental Trident M1 mesh (RandomX + RocksDB)

Operator-reproducible dual-PoS finalize under **default features** (not the
SHA-256 / `--no-default-features` lab fallback):

```bash
./scripts/experimental_trident_mesh.sh smoke-all
```

Covers TLT spend gossip, OVL/DRC account-lane submit + confirmation after
RandomX mine past artifact `pow_work_threshold`, and OVL+DRC checkpoint
finality on two RocksDB nodes. Green smoke strengthens **Experimental**
maturity only — it does not declare Public testnet.

### Automated multi-node crash smoke

`scripts/trident_multinode_crash.py` runs prebuilt node, RandomX miner, and DNS
seeder binaries with unique loopback ports and temporary datadirs. It:

1. waits for two nodes to become healthy and mutually connected;
2. verifies both nodes share genesis and converge on the initial tip set;
3. mines a block and verifies gossip convergence;
4. sends `SIGKILL` to the recorded node-B PID;
5. advances node A while B is offline;
6. restarts B with the same identity and datadir; and
7. verifies headers-first catch-up, tip convergence, and genesis stability.

Run it after building the three binaries:

```bash
cargo build -p agora-node -p agora-miner-sidecar -p agora-dns-seeder
python3 scripts/trident_multinode_crash.py --timeout 120
```

The default requires `agora_getFinality` and verifies that its response is
bound to the live tip. The temporary `--allow-pre-trident` flag remains
available only for historical pre-integration branches; Trident CI must not use
it once the finality implementation is present.

The harness owns and terminates only PIDs it starts. A global deadline bounds
all readiness, mining, and recovery waits; failures print the tail of each
isolated process log.

## CI gates (target)

Formatting; full workspace tests; clippy with warnings denied; RandomX-enabled node build/tests; RocksDB persistence tests; TypeScript tests; wallet builds; explorer build; Docker multi-node smoke; dependency/license audit (`cargo-deny`).

## Per-phase minimum

See [`../architecture/TRIDENT_PHASE0_AUDIT.md`](../architecture/TRIDENT_PHASE0_AUDIT.md) §10.

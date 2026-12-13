# Agora Network: Master Execution Roadmap

> **Canonical execution path.** Follow this document for ordered delivery.
> Architecture detail lives in
> [`docs/architecture/TRIDENT_L1.md`](docs/architecture/TRIDENT_L1.md).
> Live wiring inventory:
> [`docs/architecture/TRIDENT_REPO_AUDIT.md`](docs/architecture/TRIDENT_REPO_AUDIT.md).
> Phase 0 design freeze:
> [`docs/architecture/TRIDENT_PHASE0_AUDIT.md`](docs/architecture/TRIDENT_PHASE0_AUDIT.md).
> Test gates: [`docs/testing/TRIDENT_TEST_PLAN.md`](docs/testing/TRIDENT_TEST_PLAN.md).

**Maturity vocabulary (required):** Scaffold · Experimental · Single-node
prototype · Multi-node devnet · Public testnet · Audited production ·
Mainnet ready. Do not use “role-complete.”

---

## Current maturity verdict (honest)

| Surface | Maturity | Notes |
| --- | --- | --- |
| **Overall Trident L1** | **Public testnet** | Ceremony genesis in default ops; RandomX multi-node IBD + dual-PoS finality proven (**M3**); not mainnet |
| TLT UTXO + RandomX + GHOSTDAG (v2 mesh) | Multi-node devnet | Frozen testnet genesis v2 retained via `legacy-v2` profile |
| Trident Experimental mesh (`experimental-trident`) | Experimental · local multi-node | Distinct chain id; dual-PoS can finalize locally |
| OVL accounts / staking / execution | Experimental | Genesis-gated OVL-EVM-v1; not Ethereum-equivalent |
| DRC payments / DEX / typed objects | Experimental | Contract-free only; not XRPL-equivalent |
| Dual-PoS finality gadget | Public testnet (local/shared mesh) | PoW ∧ ≥⅔ OVL ∧ ≥⅔ DRC; independent quorums |
| Community / treasuries / passport / hubs / civic votes | Experimental · Public testnet lane | Signed Hub/Passport/Grant/Mission/Treasury/Vesting + **v33 civic proposal/vote**; local-admin `CivicSnapshot` remains non-consensus |
| Ceremony freeze (`agora-trident-testnet-1`) | **Public testnet** | Freeze-ready + live root match (**M2**); ops declaration (**M3**) |
| Public Trident testnet (`agora-trident-testnet-1`) | **Declared** | Default compose + seeder/faucet/runbook + `public_trident_mesh.sh prove` |
| Mainnet | **Not bootable** | Freeze checklist incomplete |

OVL and DRC are **L1-native targets already partially wired**, not a deployed
public multi-chain network. Historical `agora-layers` remains a lab harness.

**Preserve:** consensus hardening from PRs **#76–#81**. Port acceptance
concepts from side-branch lineage **#82–#84**; do **not** wholesale-merge the
divergent foundation scaffold into `main`.

---

## Follow this sequence

Work top-down. Do not skip to mainnet freeze or Public testnet declaration
while earlier gates are open.

1. **Keep TLT / GHOSTDAG / #76–#81 invariants green** on every PR (already done; never regress).
2. **Close Trident hardening gaps** (acceptance-aware UX, civic honesty, CI depth) — *M1 mesh proof done; honest civic votes (v33) done; CI depth remains*.
3. **Ceremony-freeze Trident testnet genesis v3** (`agora-trident-testnet-1`) — ***M2 done*** (v33 bumps fingerprint / state-transition identity; re-prove freeze).
4. **Declare Public testnet** after frozen genesis + ops + RandomX multi-node convergence — ***M3 done***.
5. **External audit + soak** → Audited production — *not done*.
6. **Mainnet genesis freeze** → Mainnet ready — *not done*.

### Next three followable milestones

| # | Milestone | Exit criteria | Maturity after |
| --- | --- | --- | --- |
| **M1** | Trident Experimental mesh hardening | **Required:** `scripts/experimental_trident_mesh.sh` green with **default-features RandomX+RocksDB** (not `--no-default-features` / SHA-256 fallback / portable store). Dual-PoS must finalize after the artifact `pow_work_threshold`. Smoke must cover TLT spend + OVL/DRC account path + checkpoint attest. Documenting a host linker/`libstdc++`/`rust-randomx` blocker is ops notes only — it does **not** close M1 | Stronger **Experimental** (operator-reproducible RandomX mesh) — **closed** |
| **M2** | Ceremony-ready Trident testnet freeze | Replace UNFROZEN draft placeholders; `genesis trident verify --mode freeze-ready` passes on the ceremony artifact; `compose_trident_state_root` equals live `TridentHeader.state_root`; `chain_id` / fingerprint documented | Freeze-ready artifact (ops declare in M3) — **closed** |
| **M3** | Public Trident testnet declaration | Frozen genesis in default ops path; seeder + faucet + runbook; RandomX multi-node IBD + finality; no mint RPCs on shared net; maturity label upgraded only when declared | **Public testnet** — **closed** |

---

## A. Foundation already shipped (historical TLT L1)

Pre-Trident Phases 1–38 delivered the hardened TLT BlockDAG that Trident
extends. Treat this section as **done context**, not open work.

### Stack locks

- Serialization: `borsh` · State: `rocksdb` · P2P: `libp2p` · Crypto: `secp256k1` / `bip39` / `bip32`
- Mining: RandomX (CPU; public-network policy); kHeavyHash (dev/stratum only — never silent public fallback)
- Clients: Tauri desktop, Expo mobile, web explorer

### Done (summary)

- [x] Monorepo + core crates; genesis v2 frozen (`afe59232…9b98`)
- [x] GHOSTDAG + DAA + Virtual UTXO + admission limits
- [x] libp2p gossip, compact blocks, GetBlock / GetHeaders IBD, orphans, scoring
- [x] Mempool / templates / fees / miner coinbase / stratum / faucet
- [x] RocksDB durable node; wallet RPC; Bech32m; vault; explorer DAG
- [x] Multi-node local smokes (`local_testnet.sh`, `smoke-ibd`, `smoke-tx`)
- [x] Consensus hardening PRs **#76–#81** (merge order, work tips, integer DAA, atomic UTXO, Virtual soft-skip, fingerprint, archival policy)
- [x] Historical layered lab (OVL rollup / DRC bridge / intent / `agora-layers`) retained for reuse — **not** canonical money
- [x] Brand system (Obsidian & Gold) across shells

Historical checklist detail that previously lived only in this file is
superseded by the Trident sections below. Ops for frozen v2 TLT:
[`docs/ops/PUBLIC_TESTNET.md`](docs/ops/PUBLIC_TESTNET.md).

---

## B. Trident L1 execution (canonical)

Aligned with Phase 0 §4 / §8. Status reflects live code +
`TRIDENT_REPO_AUDIT.md` (protocol ~v32, state `agora-trident-state-v24`,
schema 22). Checkboxes: **done** = in-tree and wired enough to exercise;
**not done** = blocks the next maturity label.

### Phase 0 — Audit & design freeze — done

- [x] Architecture + Phase 0 audit + threat/test/ops doc set
- [x] Decision: mixed model (TLT UTXO; OVL/DRC accounts); OVL-only VM; DRC contract-free
- [x] Decision: port acceptance concepts; do not merge divergent scaffold branch

### Phase 1 — Shared types + genesis v3 — done (Public testnet still open)

- [x] `NativeAssetId` / asset-aware types + `ts-rs` bindings
- [x] `TransactionAcceptance` / `AcceptanceBitmap` types (concepts from #82–#84)
- [x] Trident fingerprint / state-transition version strings
- [x] Genesis artifact v3 schema + draft (`docs/genesis/trident.testnet.genesis.draft.json`) — **UNFROZEN** (fail-closed gate)
- [x] Experimental freeze-ready artifact (`trident.experimental.public-testnet.json`)
- [x] Ceremony freeze-ready artifact (`trident.testnet.genesis.json`, `agora-trident-testnet-1`) — **M2**; maturity **Public testnet** after **M3**
- [x] Block 0 Borsh manifest, Meta envelope, `TridentHeader`, datadir identity
- [x] Freeze-ready-only live materializer + `AGORA_TRIDENT_GENESIS_FILE` node path
- [x] Live `compose_trident_state_root` equals `TridentHeader.state_root` on ceremony materialize (**M2**)

### Phase 2 — Multi-asset state transition + acceptance — mostly done

- [x] Native OVL/DRC account stores + supply accounting on L1 apply path
- [x] Acceptance statuses used on typed lanes (fees only from Accepted)
- [x] Atomic apply/journal for multi-lane bodies; schema migrate/reindex helpers
- [x] Mempool / template / gossip / compact typed lanes (append-only discriminants)
- [x] RPC submits + `agora_getAccountBalances`; explorer protocol-lane reads
- [ ] Acceptance-first confirmation UX everywhere (explorer/wallet still mixed depth vs finality language in places)
- [ ] Full crash-injection / arrival-order suite green in CI for Trident datadirs

### Phase 3 — Staking + dual-PoS finality — Experimental done (public mesh open)

- [x] OVL/DRC staking txs + validator/pool state
- [x] Checkpoint attestation gossip + certificate evaluate path
- [x] Finality = PoW work threshold ∧ ≥⅔ OVL ∧ ≥⅔ DRC (no price oracle)
- [x] Equivocation evidence hooks
- [x] Local Experimental mesh recorded finalize (see ops doc)
- [x] Operator-reproducible **default-features** RandomX+RocksDB dual-PoS mesh as default smoke (**M1**; SHA-256 fallback runs do not count)
- [x] Public shared mesh finality under frozen genesis (`public_trident_mesh.sh prove`) (**M3**)

### Phase 4 — OVL execution + DRC payment modules — Experimental done (parity incomplete)

- [x] OVL account transfer + Agora-signed execution envelope
- [x] OVL-EVM-v1 (`revm` Shanghai), genesis-gated; raw EVM separate gossip/pool
- [x] DRC typed payments, escrow, Checks, channels, trust lines, issued controls, tickets, multisign, DEX offer create/cancel
- [x] Fail-closed: no DRC VM / deploy / Hook / generic execution RPC
- [ ] Deeper OVL gas/fee unification & production hardening (still not Ethereum-equivalent)
- [ ] Broader DRC capability depth per XRPL profile (paths/AMM/rippling remain out / incomplete)

### Phase 5 — Governance & community — partial

- [x] Protocol treasuries (debit-only disbursement lane)
- [x] Vesting unlock lane
- [x] Hub / Grant / Mission registration lanes
- [x] Passport attestation lane
- [x] Admin civic constitution / forum / Ecclesia RPC prototype (local-admin only)
- [x] Honest on-chain civic voting lane (signed `CivicProposalTx` / `CivicVoteTx` + TLT-UTXO weight; protocol v33) — **not** wrapping unsigned `CivicSnapshot`
- [ ] Merchant Network UX beyond wallet builders (docs still Scaffold)

### Phase 6 — Migration + layer retirement — partial

- [x] Docs: layers are historical lab; Trident is canonical money locus
- [x] Migration snapshot helpers labeled Scaffold in `agora-layers-runtime`
- [ ] Operator decision + tooling dry-run for any experimental layer balances (default: do not migrate; relaunch native)
- [ ] Retire mint/credit paths from any shared-network ops surface

### Phase 7 — Devnet / testnet preparation — in progress

- [x] Experimental compose profile + `experimental_trident_mesh.sh` / smoke (**M1**)
- [x] Ceremony freeze-ready `agora-trident-testnet-1` + live root match (`trident_ceremony_freeze.sh prove`) (**M2**)
- [x] Schema report/migrate/reindex CLI
- [x] OpenAPI sketch + TLS notes; faucet treasury mode for v2 + ceremony secret hex
- [x] Default ops path boots ceremony-frozen Trident testnet (**M3**)
- [x] Public seeder / faucet / runbook for Trident mesh (**M3**)
- [ ] CI: full node RandomX+RocksDB + Trident multi-node crash smoke on every merge gate that claims readiness
- [ ] External audit + soak (Audited production)
- [ ] Mainnet freeze checklist (`docs/governance/MAINNET_GENESIS_FREEZE.md`)

---

## C. Explicit non-goals (do not schedule as “almost done”)

- Wholesale merge of `cursor/agora-foundation-scaffold-*` / #82–#84 branch onto `main`
- DRC smart contracts, bytecode, Hooks, or VM
- Mining OVL or DRC; price-oracle stake or fee conversion
- Silent kHeavyHash fallback on public networks
- Declaring Public testnet / Mainnet ready without freeze + maturity label change
- Embedding infrastructure servers or operator keys in light clients

---

## D. Directory map

See [`PROJECT_STRUCTURE.md`](PROJECT_STRUCTURE.md).

```
agora-network/
├── core/                   # Rust consensus, state, P2P, RPC, labs
├── apps/                   # Desktop, mobile, explorer, shared light-client
├── docs/                   # Architecture, core module specs, ops
└── infrastructure/         # DNS seeder, stratum, faucet
```

---

## E. Immediate commands

```bash
# Workspace
cargo check --workspace
cargo test --workspace

# Frozen v2 TLT local mesh
./scripts/local_testnet.sh

# Experimental Trident mesh (lab chain id)
./scripts/experimental_trident_mesh.sh smoke-all

# M2 ceremony freeze prove
./scripts/trident_ceremony_freeze.sh prove

# M3 Public Trident mesh prove (RandomX+RocksDB dual-PoS)
./scripts/public_trident_mesh.sh prove

# Genesis gates (draft must fail freeze-ready while UNFROZEN)
cargo run -p agora-node -- genesis trident verify \
  --file docs/genesis/trident.testnet.genesis.draft.json --mode draft
! cargo run -p agora-node -- genesis trident verify \
  --file docs/genesis/trident.testnet.genesis.draft.json --mode freeze-ready
cargo run -p agora-node -- genesis trident verify \
  --file docs/genesis/trident.testnet.genesis.json --mode freeze-ready
```

> Stabilize the capital (TLT + #76–#81). Expand the provinces (Trident lanes).
> Freeze only what ceremony owns. Never claim a maturity level you have not earned.

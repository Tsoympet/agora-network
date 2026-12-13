# Trident repository audit

**Maturity:** Scaffold (snapshot of live code and docs; not a production audit).  
**Status line:** `TRIDENT L1 FUNCTIONAL COMPLETENESS — INCOMPLETE`  
**Not** public-testnet ready. **Not** mainnet ready.

This document is a whole-repo inventory of what is wired on the current
three-lane BlockDAG branch versus what remains unfinished, unwired, or
honestly incomplete. It does not claim XRPL, Ethereum, or Bitcoin
equivalence.

Canonical design remains [`TRIDENT_L1.md`](TRIDENT_L1.md) and
[`TRIDENT_PHASE0_AUDIT.md`](TRIDENT_PHASE0_AUDIT.md). Asset-specific
parity files keep their own `INCOMPLETE` status lines.

---

## Snapshot constants

| Constant | Value | Notes |
| --- | --- | --- |
| `TRIDENT_PROTOCOL_VERSION` | 33 | Shared by `agora-p2p` fingerprint and `agora-state-machine` genesis. v33 appends civic proposal/vote gossip; v32 vesting; v31 treasury; v30 Hub / Grant / Mission |
| Datadir `SCHEMA_VERSION` | 22 | Experimental; `OVL_EVM_SCHEMA_VERSION` is also 22 |
| DRC fee-burn schema | 20 | Lifetime burned counters |
| DRC ledger-index datadir | 21 | Common live-object / receipt rebuild |
| Combined body v18 | offer create/cancel only | Empty history keeps the frozen root |
| Combined body v20 | passport wrap v19 | Empty passports stay off the empty wire; passport-only bodies write empty offer+covenant vecs |
| Combined body v21 | hub/grant/mission wrap | Empty new lanes stay off the frozen wire; community-only bodies write empty offer+covenant+passport vecs |
| Combined body v22 | treasury wrap | Empty treasury stays off the frozen wire |
| Combined body v23 | vesting wrap | Empty vesting stays off the frozen wire; vesting-only bodies write empty treasury |
| Combined body v24 | civic wrap | Empty civic stays off the frozen wire; civic-only bodies write empty vesting |
| DA body wrap | v5 | Empty `data_commitments` keep the v4 root |
| Consensus / tx signing | secp256k1 | No custom crypto |
| Outer encoding | Borsh | JSON-RPC is a convenience surface |

---

## What is live on one BlockDAG

Finality is still **TLT PoW work threshold ∧ ≥⅔ OVL stake ∧ ≥⅔ DRC stake**.
Independent quorums; no price-oracle mixing.

| Lane | Consensus | Gossip | Mempool / template | RPC | Client |
| --- | --- | --- | --- | --- | --- |
| TLT UTXO + RandomX | Wired | `NetworkMessage::Transaction` / `Block` / compact | Wired | `agora_submitTransaction`, `agora_getBalance` (UTXO only), `agora_getUtxos` | Desktop / mobile send + explorer |
| TLT covenants v2 | Wired (Experimental) | `NetworkMessage::TltCovenant` (appended after offer cancel) | Wired; typed compact lane 28 | `agora_submitTltCovenant`, `agora_getTltCovenant` | Shared builder + desktop/mobile P2PKH send |
| OVL account transfer | Wired | `AccountTransfer` | Wired | `agora_submitAccountTransfer` | Shared builder + desktop/mobile send |
| OVL execution (intrinsic gas) | Wired | `OvlExecution` | Wired | `agora_submitOvlExecution` | Shared v1 builder (empty calldata) + desktop/mobile send |
| OVL-EVM-v1 (`revm` Shanghai) | Experimental, genesis-gated | `NetworkMessage::OvlRawExecution` (v26); not on the Agora-signed topic | Separate raw pool + process-local inbox → template | Canonical `eth_*` / `net_*` / `web3_clientVersion`; `eth_sendRawTransaction` gossips raw | Canonical `eth_*` reads; opt-in `raw-evm.ts` helper signs/sends with an explicit secp256k1 key (never the Agora vault) |
| DRC payments + XRPL-like objects | Wired (Experimental) | Typed envelopes through offer cancel | Wired; family reservations | Typed submit/get methods | Shared builders for payment, DEX, escrow, Checks, channels, tickets, regular key, signer list, deposit preauth, account policy, trust lines, issued controls |
| DRC native DEX | Wired (Experimental) | `DrcOfferCreate` / `DrcOfferCancel` | Wired | Create/cancel + offer/account/book reads | Shared builders + desktop/mobile native-DRC-vs-issued send |
| Dual-PoS finality / staking | Wired (Experimental) | `CheckpointAttestation`, `StakeTx` | Wired | Validator / pool / `agora_submitStakeTx` | Light-client reads exist |
| Protocol treasuries / community / civic | Passport + Hub/Grant/Mission + treasury + vesting + civic: Wired (Experimental / Public testnet lane) | `PassportAttestation` (v29), Hub/Grant/Mission (v30), `TreasuryDisbursement` (v31), `VestingUnlock` (v32), `CivicProposal`/`CivicVote` (v33) | Passport 30; hub/grant/mission 31–33; treasury 34; vesting 35; civic 36–37 | Passport + hub/grant/mission + treasury + vesting + civic submit/get/nonce/summary; `agora_getCommunityRegistry` / `agora_getProtocolTreasuries` | Shared builders + submit. No unsigned mutation RPC |
| DA commitments | Apply + journal + TLT fee | `NetworkMessage::DataCommitment` (v25) | Wired; default Experimental boot + `DA_INCLUSION_FEE_TLT` | `agora_submitDataCommitment` / `agora_getDataCommitment` | Light-client query + submit wrappers |

`agora_getBalance` remains the TLT UTXO sum. Native OVL/DRC account
balances and shared nonces are `agora_getAccountBalances`. Ethereum
`eth_getBalance` is OVL-EVM wei and is a different ledger.

---

## P2P and compact blocks

`NetworkMessage` Borsh discriminants are append-only through
`CivicVote` (44). Hub/Grant/Mission use 38–40; treasury uses 41;
vesting uses 42; civic proposal/vote use 43–44.

`compact_from_block` keeps UTXO-only `CompactBlock`. Named typed lanes use
`TypedCompactBlock` with a per-kind short-id list so offers, covenants, DA,
detached DRC multisign attachments, and passport attestations cannot enter
UTXO short ids. Attachments are indexed in the mempool (`body_commitment_id`)
and gossiped on the tx topic before compact. Passport short ids use the
attestation id. Reconstruction miss or unknown kind falls back to GetBlock.
`Block::requires_full_body_gossip` remains the gate that UTXO compact cannot
be used for typed bodies.

IBD (`GetBlock`, orphan pool, headers-first catch-up) is wired for
stored blocks. Compact misses follow the same full-body path.

---

## RPC surface

The dispatcher in `agora-rpc` is the canonical method list. Node HTTP
auth (`AGORA_RPC_TOKEN`) leaves public chain/object reads open and
gates wallet, mining, faucet, and submit paths.

**Wired and token-gated (wallet / operator):** TLT UTXO
`agora_getBalance` / `agora_getUtxos` / `agora_getAccountBalances`,
submits, mining template, faucet, civic write RPCs.

**Wired and public:** DAG/block/tx/mempool/node/fee, TLT covenant
lookup, data-commitment lookup, every implemented DRC `Get*` family method (payments through
DEX offers, objects, receipts, channels, trust lines, issued controls),
finality/validator/supply/treasury/registry, passport attestation and issuer
nonce reads, constitution board reads.
Ethereum JSON-RPC reads are public; `eth_sendRawTransaction` requires a
token.

Wallet-sensitive `agora_getBalance` / `agora_getAccountBalances` /
`agora_getUtxos` stay token-gated.

There is no `agora_submitDrcExecution` or generic `agora_submitExecution`.

---

## Clients

| Surface | What it does | Honest gap |
| --- | --- | --- |
| `apps/shared/light-client` | Tip sync, TLT coinselect/Merkle, vault, `sendTransfer`, typed-lane builders for every admitted DRC family plus TLT covenant P2PKH, OVL transfer/execution v1, signed passport attestations, signed Hub/Grant/Mission registrations, treasury disbursements, and vesting unlocks, Trident light-finality helper, native three-asset balance query, TLT covenant + DRC DEX/object reads, DA get/submit wrappers, canonical `eth_*` reads, opt-in raw-EVM signer | Keys stay on device. No RandomX recompute. Raw EVM uses an explicit key, not the mnemonic vault |
| Desktop / mobile wallets | TLT UTXO send, TLT covenant P2PKH, OVL transfer/execution v1, DRC payment v4, DRC offer create/cancel, read-only native DEX book page, and DRC families including escrow, Checks, ticket, regular key, deposit preauth, trust line, issued transfer/clawback, payment channels (create/fund/claim/close), signer list, and account policy via `sendDrcWalletFamily` | Offer create is native DRC vs one issued asset. Channel claim takes an explicit claim-signature hex; keys stay in the vault |
| Explorer | DAG, tx lookup, protocol-lane reads (covenant/offer/escrow/check/DA/passport/hub/grant/mission/treasury/vesting), DRC account objects, DEX book page, mempool, node, governance panel | Read-only book. Order-entry stays in wallets |
| `agora-layers` HTTP | Historical lab; loopback | Non-canonical; mixed unauthenticated mutations |

Light clients stay light: they call JSON-RPC; they do not embed
infrastructure servers or store operator keys.

---

## Community, governance, treasuries

| Component | Maturity | Wiring |
| --- | --- | --- |
| Civic constitution / forum prototype | Experimental administrative RPC | **Local-admin only.** Unsigned JSON (`CivicSnapshot` at `meta/governance`). Vote weight caller-supplied. Not gossiped. See `docs/core/governance.md` |
| Honest on-chain civic votes | Public testnet lane (Experimental depth) | Signed `CivicProposalTx` / `CivicVoteTx` (v33). TLT-UTXO quadratic weight at apply. `canonical_civic_root` in state root v17. TextSignal only; no execute side effects |
| Canonical Hub registry | Experimental | Signed `HubRegistration` lane: apply/journal/gossip/mempool/RPC/light-client. First coordinator signs; apply writes Active hub |
| Canonical Passport attestations | Experimental | Signed `PassportAttestation` lane: apply/journal/gossip/mempool/RPC/light-client |
| Canonical Grant / Mission registry | Experimental | Signed `GrantRegistration` / `MissionRegistration` lanes. Registrar/sponsor must be an active hub coordinator |
| Protocol treasuries | Experimental | Signed `TreasuryDisbursement` lane: controller + authorization_root + nonce. Debits existing treasury only (no mint). TLT creates a UTXO; OVL/DRC credits the account |
| Vesting unlock | Experimental | Signed `VestingUnlock` lane: beneficiary + schedule identity + nonce. Time source is the including block `timestamp_ms` (schedules have timestamps, not blue-score). Linear after start; 0 before cliff. Unlocked progress is in the governance root. No mint |
| Merchant / Passport / Grants docs | Scaffold | Specs. Passport consensus is the attestation lane above, not merchant UI |

Community Definition of Done remains **INCOMPLETE**. On-chain state is
limited to balances, txs, governance, treasuries, and justified
attestations. Infrastructure (indexers, relays, sequencers) stays off
the device.

---

## Data availability

`Block.data_commitments`, atomic apply/journal, mempool reservation,
`NetworkMessage::DataCommitment` gossip, template selection, and
`agora_submitDataCommitment` / `agora_getDataCommitment` exist. Default
Experimental boot binds the DA fingerprint to the live mesh. Accepted
authorizations burn `DA_INCLUSION_FEE_TLT` (0.01 TLT) from the operator's
P2PKH UTXOs and increment TLT burned supply. Submit/apply fail without
fingerprint or without funds. Get distinguishes pending / accepted /
confirmed (work depth) / finalized (full PoW ∧ OVL quorum ∧ DRC quorum) /
conflict_lost / reverted and never maps lab `recordDa` to finality.
See [`../core/data-availability.md`](../core/data-availability.md).

---

## Asset parity (do not upgrade these lines)

| Asset | Canonical status | Highest honest claim |
| --- | --- | --- |
| TLT | `TALANTON BITCOIN FUNCTIONAL PARITY — INCOMPLETE` | Live UTXO/RandomX/GHOSTDAG is Multi-node devnet. Covenants are Experimental. No wrapped TLT, no v1 locktime/sequence, no 5-node production audit |
| OVL | `OVOLOS ETHEREUM FUNCTIONAL PARITY — INCOMPLETE` | Shanghai-gated OVL-EVM-v1 + 100% base-fee burn is Experimental. Raw-EVM gossip (v26) is Experimental and is not Ethereum txpool equivalence |
| DRC | XRPL capability profile: Experimental / Partial | Contract-free closed operations plus native DEX. No paths, AMM, rippling, Hooks, or XRPL wire parity |

DRC never receives a VM, bytecode, Hook, or user-defined program. OVL
is the only programmable domain.

---

## Persistence, genesis, CI

- Testnet genesis v2 is frozen in-repo. Trident v3 public draft remains
  **UNFROZEN** (fail-closed). Mainnet is not bootable. Public Trident
  testnet is not declared.
- `docs/genesis/trident.testnet.genesis.json` is the **M2** ceremony
  freeze-ready artifact (`agora-trident-testnet-1`, generated secp256k1
  validators, RandomX, dual-PoS). Maturity **Experimental**. Prove with
  `./scripts/trident_ceremony_freeze.sh prove`. Not Public testnet.
- `docs/genesis/trident.experimental.public-testnet.json` is a labeled
  **Experimental** mesh freeze-ready artifact (generated secp256k1
  validators, `agora-trident-experimental-testnet-1`, RandomX, dual-PoS
  genesis sets). Not mainnet. Default docker-compose stays on frozen v2;
  profile `experimental-trident` is the only compose path that points at
  it.
- Freeze-ready v3 artifacts (not the public draft) can be materialized into
  live Block 0 UTXO/account/treasury/validator state. `compose_trident_state_root`
  must equal the live `TridentHeader` state root before commit.
  `AGORA_TRIDENT_GENESIS_FILE` boots that datadir; `AGORA_GENESIS_FILE` stays
  v2-only. Empty genesis env vars are treated as unset so the Experimental
  compose profile can clear the image default.
- Schema migrations exist as library helpers. `agora-node schema
  report|migrate|reindex --data PATH` runs the supported rebuilds
  (19→20 fee-burn, 20→21 ledger index with applied order, 21→22 marker,
  object reindex). It does not freeze genesis.
- Fast CI excludes `agora-node`, `agora-consensus`, `agora-p2p`,
  miner sidecar, stratum, seeder, and faucet. Node tests with default
  RocksDB features require `librocksdb-sys` native headers.

---

## Remaining high-confidence gaps

These are real unfinished paths, not parity slogans:

1. **External audit + soak (Audited production)** — Public testnet (**M3**)
   is declared: ceremony genesis in default ops, seeder/faucet/runbook,
   and `./scripts/public_trident_mesh.sh prove` (RandomX+RocksDB dual-PoS).
   Not mainnet. The UNFROZEN draft stays fail-closed. Legacy frozen v2
   remains on the `legacy-v2` compose profile (never finalizes).
2. **Local-admin `CivicSnapshot` stays non-consensus** — forum /
   `agora_castGovVote` remain trusted-caller JSON at `meta/governance`.
   Honest on-chain votes use **new** signed envelopes
   (`CivicProposalTx` / `CivicVoteTx`, protocol v33) with apply-time
   TLT-UTXO quadratic weight and `canonical_civic_root` in the Trident
   state root. Do not wrap the unsigned snapshot. See
   `docs/core/governance.md`.
3. **`TridentHeader` stays off the gossip wire** — required. Frozen v2
   history and compact IBD identify vertices by `Block::id()`
   (`BlockHeader`). Collapsing that onto `TridentHeader.commitment_hash()`
   would change parent hashes and break the frozen mesh. Trident isolation
   uses the network fingerprint (artifact identity). RPC now reports both
   hashes on Trident datadirs; `genesis_hash` remains the gossip id.

Intentionally out of scope (must stay unwired): DRC VM, TLT mining of
OVL/DRC, price-oracle stake mixing, silent kHeavyHash public PoW
fallback, embedding infra servers in light clients.

---

## This snapshot's wiring

This audit close-out adds:

- `agora_getAccountBalances` — TLT UTXO sum plus native OVL/DRC
  account balance and nonce, without changing `agora_getBalance`.
- Shared light-client wrappers for that method, TLT covenants, DRC
  DEX/escrow/check/ticket/trust-line reads, submit helpers, and
  canonical `eth_chainId` / `eth_blockNumber` / `eth_getBalance`.
- Public (no-token) access for every implemented DRC `Get*` family
  method, including escrow, Checks, channels, trust lines, issued
  controls, and DEX offer pages.
- Explorer protocol-lane panel and desktop/mobile native OVL/DRC
  balance display.
- `Block::requires_full_body_gossip` so compact gossip cannot forget a
  typed lane.
- Protocol v25 `NetworkMessage::DataCommitment` gossip, mempool
  reservation, template selection on default Experimental boot, TLT
  inclusion-fee debit (`DA_INCLUSION_FEE_TLT`), and
  `agora_submitDataCommitment` / `agora_getDataCommitment` with honest
  pending/accepted/confirmed/finalized statuses.
- Device-local typed-lane builders (`typed-lanes.ts` + `typed-lanes-drc.ts`)
  for DRC payment v4, DRC offer create/cancel, remaining DRC families
  (escrow, Checks, payment channels, tickets, regular key, signer list,
  deposit preauth, account policy, trust lines, issued controls), TLT
  covenant P2PKH, OVL account transfer, and Agora-signed OVL execution v1.
  Desktop/mobile submit those envelopes without embedding a node. Raw EVM
  signing lives in `raw-evm.ts` with an explicit secp256k1 key and is not
  mixed into the Agora mnemonic vault. Passport attestations use
  `typed-lanes-passport.ts`.
- `agora-node schema report|migrate|reindex` for supported library
  rebuilds. Civic write RPCs stay local-admin.
- Protocol v26 `NetworkMessage::OvlRawExecution` gossip and a separate
  raw mempool. Version 2 remains rejected by the Agora-signed pool.
- Protocol v27 `NetworkMessage::TypedCompactBlock` named-lane compact
  gossip. UTXO `CompactBlock` is unchanged.
- Protocol v28 `NetworkMessage::DrcMultisignAttachment` plus mempool
  `body_commitment_id` index and compact lane 29. Miss still GetBlock.
- Protocol v29 `NetworkMessage::PassportAttestation` (discriminant 37),
  compact lane 30, mempool issuer reservation, apply/journal revert,
  and `agora_submitPassportAttestation` / `agora_getPassportAttestation`
  / `agora_getPassportIssuerNonce`.
- Protocol v30 `NetworkMessage::HubRegistration` / `GrantRegistration` /
  `MissionRegistration` (discriminants 38–40), compact lanes 31–33, body
  wrap v21, dedicated coordinator/registrar/sponsor nonces, apply/journal
  revert, submit/get/nonce RPC, and `typed-lanes-community.ts`. No
  unsigned mutation RPC.
- Freeze-ready-only live Block 0 materializer: TLT UTXOs, OVL/DRC liquid
  accounts (allocation − vesting − self-bond), artifact treasuries/controls,
  epoch-zero validators, `compose_trident_state_root` vs live
  `TridentHeader.state_root`, `AGORA_TRIDENT_GENESIS_FILE` boot, and
  `agora-node genesis trident materialize`. Public draft stays UNFROZEN.
- Protocol v31 `NetworkMessage::TreasuryDisbursement` (discriminant 41),
  compact lane 34, body wrap v22, controller + authorization_root, debit-only
  spend, submit/get/nonce RPC, and `typed-lanes-treasury.ts`.
- Protocol v32 `NetworkMessage::VestingUnlock` (discriminant 42), compact
  lane 35, body wrap v23, state `agora-trident-state-v24`, beneficiary-signed
  claim against genesis schedules, unlocked progress in
  `agora-governance-treasury-root-v3`, submit/get/nonce RPC, and
  `typed-lanes-vesting.ts`. Time source is block `timestamp_ms`.
- Protocol v33 `NetworkMessage::CivicProposal` / `CivicVote` (43–44),
  compact lanes 36–37, body wrap v24, state `agora-trident-state-v25`,
  state-root domain `agora-trident-state-root-v17`, apply-time TLT-UTXO
  quadratic weight, `canonical_civic_root`, submit/get/list/summary RPC,
  and `typed-lanes-civic.ts`. Local-admin `CivicSnapshot` unchanged.
- `agora_getNodeInfo` keeps `genesis_hash` as the gossip `BlockHeader`
  id and, on a Trident datadir, also reports `trident_header_hash`,
  `artifact_identity`, and `block_zero_commitment`. IBD/mining stay on
  `BlockHeader`.
- Experimental public-testnet freeze-ready JSON
  (`trident.experimental.public-testnet.json`) with generated secp256k1
  OVL/DRC validators, nonzero timestamp, RandomX-only, dual-PoS genesis
  sets, `validate_freeze_ready` + live materialize lock, and an
  Experimental-only docker-compose profile. Public draft stays UNFROZEN.
- `agora_getDrcBookOffers` accepts human-readable book sides
  (`native_drc` / issued issuer+currency, Bech32m or hex). Explorer
  protocol-lane panel looks up every wired typed-lane id and pages the
  native DEX book. Order-entry stays in wallets.
- Desktop/mobile send DRC families through `sendDrcWalletFamily`,
  including channel create/fund/claim/close, signer-list
  (`address,weight` lines + quorum), and account-policy action select.
  Channel claim/create take explicit claim-key or claim-signature hex
  on device; they do not embed a node. Experimental generated keys use
  `accountFromSecretHex` / `sendTransferFromAccount` and
  `sendCheckpointAttestation` (device-local). `agora_getFinality` now
  returns the signable checkpoint `body`.
- Local Experimental mesh runbook:
  `scripts/experimental_trident_mesh.sh` +
  `scripts/experimental_trident_smoke.mjs`. **M1 path:**
  `./scripts/experimental_trident_mesh.sh smoke-all` with default
  features (RandomX + RocksDB) — TLT spend, OVL/DRC account transfers,
  RandomX mine past `pow_work_threshold`, dual-PoS finalize.
  `--no-default-features` / SHA-256 fallback is lab-only and does **not**
  close M1. Recorded results in `docs/ops/PUBLIC_TESTNET.md`. Not Public
  testnet. Trident boot applies artifact `pow_work_threshold` as live
  `FinalityPowPolicy`. Desktop/mobile include a read-only
  `agora_getDrcBookOffers` page (native DRC vs one issued asset).
  Order-entry stays in the send form.

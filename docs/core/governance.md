# Civic governance (`agora-governance`)

> **Status: split surface.** Unsigned `CivicSnapshot` + forum / `agora_castGovVote`
> JSON-RPC remain **local-admin** Meta-CF (trusted caller, caller-supplied weight).
> Honest on-chain Ecclesia votes use protocol **v33** `CivicProposalTx` /
> `CivicVoteTx` (secp256k1-bound, TLT-UTXO quadratic weight, journaled civic root).
> TextSignal has no execute side effect. Not Audited production / not Mainnet ready.
> See [`PATH_TO_COMPLETE_CHAIN.md`](../governance/PATH_TO_COMPLETE_CHAIN.md).

Agora’s civic model — **Constitution**, **elected ranks**, **voting chambers**,
and **proposal lifecycle** — plus launch-security vote math (quadratic + whale
cap). The crate is the intended protocol shape; node wiring is still soft-auth.

Human-readable charter: [`docs/governance/CONSTITUTION.md`](../governance/CONSTITUTION.md).

## Compared to other chains

| Piece | Agora | Analog |
| --- | --- | --- |
| Higher law | Constitution v1 (`constitution-v1` + content hash) | Tezos amendment / EOS constitution |
| Lifecycle | Deposit → Voting → Tally → Timelock → Execute | Cosmos Hub `x/gov` |
| Tracks / where votes happen | **Ecclesia** / **Boule** / **Archon Collegium** | Polkadot OpenGov tracks + council |
| Vote weight (Ecclesia) | `⌊√capped⌋` after 5% supply whale cap | Quadratic voting (launch security) |
| Officers | Archons, Bouleutai, Tamiai (Greek ranks) | Council / fellowship seats |

Bitcoin/Ethereum-style **off-chain** rough consensus still applies to client
software; this crate defines **binding civic acts** once the node wires the
engine to state/RPC.

## Elected ranks

| Rank | Greek | Seats (v1) |
| --- | --- | --- |
| Archon Eponymous | Ἄρχων Ἐπώνυμος | 1 |
| Archon Basileus | Ἄρχων Βασιλεύς | 1 |
| Archon Polemarch | Ἄρχων Πολέμαρχος | 1 |
| Bouleutes | Βουλευτής | 21 |
| Tamias | Ταμίας | 3 |

Code: `CivicRank`, `OfficeBoard`.

## Where proposals are voted

| Chamber | Who | Weight |
| --- | --- | --- |
| **Ecclesia** | All TLT holders | Quadratic + whale cap |
| **Boule** | Seated Bouleutai (+ Archons) | 1 seat = 1 vote |
| **Archon Collegium** | Three Archons | 1 Archon = 1 vote |

`primary_chamber(kind)` maps each `ProposalKind` to a chamber (Constitution Art. IV).

## Proposal kinds

`TextSignal`, `ParameterChange` (minor→Boule / major→Ecclesia), `TreasurySpend`
(needs Tamias sponsor), `SoftwareUpgrade`, `RankElection`, `RankImpeachment`,
`ConstitutionAmendment` (needs Basileus or 2-of-3 Archon assent),
`EmergencyAction` (Archon Collegium).

## Engine API

```rust
use agora_governance::{GovernanceState, ProposalKind, CivicRank, VoteChoice};

let mut gov = GovernanceState::genesis(/* eligible ecclesia power */ 10_000);
let id = gov.submit_proposal(author, "title", "summary", kind, /*slot*/ 0)?;
gov.add_deposit(id, gov.params.min_deposit)?;
gov.open_voting(id, now)?;
gov.cast_vote(id, voter, VoteChoice::Yes, raw_balance, total_supply)?;
gov.tally(id)?;
gov.enter_timelock(id, now)?;
gov.execute(id, now + gov.params.timelock_slots)?;
```

## Quadratic voting (launch security)

```
capped = min(raw_balance, total_supply * 5 / 100)
effective = isqrt(capped)
```

| Item | Role |
| --- | --- |
| `quadratic_votes` | Pure √ mapping |
| `apply_whale_cap` | 5% supply clamp |
| `tally_quadratic_votes` | Electorate → `EffectiveVote` rows |

## Status

| Layer | Status |
| --- | --- |
| Constitution text + hash | yes (document) |
| Ranks / chambers / proposal engine | yes (in-process) |
| Community board (forum + acks) | yes (local) |
| Node Meta CF persistence (`meta/governance`) | yes — **local**, not consensus-derived |
| Canonical authorization policy commitment | yes — genesis/state-root scaffold |
| TLT/OVL/DRC protocol treasury identities + balances | yes — genesis balances plus signed `TreasuryDisbursement` spend |
| Hub/Passport/Grant/Mission schemas + bounded root | yes — canonical read-only scaffold |
| JSON-RPC civic methods (`meta/governance`) | yes — **trusted caller** prototype (local-admin) |
| Explorer ballot panel + desktop vote UI | yes (drives local-admin RPC) |
| Signed on-chain civic proposal + Ecclesia ballot | yes — protocol **v33** (`CivicProposalTx` / `CivicVoteTx`) |
| TLT-UTXO-derived quadratic weight | yes — apply-time UTXO sum; not caller-supplied |
| Canonical civic root in Trident state root | yes — `agora-trident-state-root-v17` |
| Locked deposits / chamber execute side effects | **not** in v1 TextSignal lane |
| L2/L3 operator sets as Ecclesia ranks | out of scope |

## Canonical Phase 5a scaffold

`agora-state-machine` now initializes a separate
`governance/consensus/policy` record plus three fixed-denomination treasuries:

| Treasury | Asset |
| --- | --- |
| `tlt_security` | TLT |
| `ovl_builder` | OVL |
| `drc_community` | DRC |

Their authorization policy and balances commit into the Trident state root.
`agora_getProtocolTreasuries` exposes policy, balances, controller, and nonce.
Controller-signed `TreasuryDisbursement` (protocol v31) debits an existing
treasury only; it never mints. TLT creates a UTXO at the beneficiary; OVL/DRC
credit the account module.

The committed policy catalog includes the Trident OVL Technical, DRC Community,
Ecclesia, miner-signaling, and limited Security Council paths from
`AGORA_CONSTITUTION.md`. It records multi-chamber upgrade requirements,
treasury-specific chambers, grant milestone/COI requirements, extended
timelocks, and mandatory emergency expiry/post-action ratification.

No unsigned civic RPC can mutate these records. Existing `meta/governance`
proposal/forum endpoints remain `administrative_local` and excluded from the
canonical governance root **and** from the new civic consensus root.

### Honest on-chain civic lane (protocol v33)

New envelopes — **not** a wrap of `CivicSnapshot`:

| Envelope | Role |
| --- | --- |
| `CivicProposalTx` | Author-signed TextSignal proposal; opens voting on apply |
| `CivicVoteTx` | Voter-signed Ecclesia ballot; weight from live TLT UTXOs |

Apply path (`agora-state-machine::civic_state`):

1. Verify secp256k1 signature bound to `chain_id` + genesis.
2. Snapshot total TLT UTXO supply at proposal open (whale-cap / eligible basis).
3. On vote, sum the voter's TLT UTXOs; apply 5% whale cap + `⌊√⌋` quadratic.
4. Persist proposal + ballot under `civic/v1/…`; fold into
   `canonical_civic_root` (rolling), committed by
   `compose_trident_state_root` (`agora-trident-state-root-v17`).
5. Gossip: `NetworkMessage::CivicProposal` / `CivicVote` (protocol **v33**),
   compact lanes 36/37, block body wrap v24.

Local-admin `agora_castGovVote` / `CivicSnapshot` remain for forum UX only.
Maturity: **Public testnet** experimental civic lane — not Audited production,
not Mainnet ready. TextSignal has no protocol execute side effect.

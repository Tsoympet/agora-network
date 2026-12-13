# Public Trident testnet operations

Agora **Public testnet** boots ceremony-frozen Trident
(`agora-trident-testnet-1`) from
[`../genesis/trident.testnet.genesis.json`](../genesis/trident.testnet.genesis.json).
PoW is RandomX-only (`ChainParams::testnet`). Dual-PoS finality requires the
artifact `pow_work_threshold` plus ≥⅔ OVL and ≥⅔ DRC checkpoint stake.

Maturity: **Public testnet**. Not mainnet. Not Audited production.

Do **not** point `AGORA_GENESIS_FILE` (v2) and `AGORA_TRIDENT_GENESIS_FILE`
at the same process. Do not reuse one datadir for both protocols. The
UNFROZEN draft
[`../genesis/trident.testnet.genesis.draft.json`](../genesis/trident.testnet.genesis.draft.json)
remains fail-closed for freeze-ready checks.

Ceremony identities (M3 rotation: ceremony-owned public keys; retired M2 lab fill `0xb1/0xb2/0xb3`):

```text
chain_id: agora-trident-testnet-1
artifact identity (genesis_hash field): c2cab39d20f5b6aaee0741a1b07a91ec96a937348938508fdd6c705325ade842
network_fingerprint: d1770d48a3931550f4bfeec730744f2ef0e572f0fa0e64f5dedfe8d09b685a65
(protocol v33 civic lane; state `agora-trident-state-v25`; ceremony-owned keys unchanged)
```

Operator secrets (faucet / dual-PoS attest): [`../genesis/ceremony-testnet.operator-secrets.json`](../genesis/ceremony-testnet.operator-secrets.json).
Consensus builders embed **public keys only**.

## Quick start (Docker — default ops)

```bash
docker compose up --build seeder node-a
# optional second peer
docker compose up --build node-b
# mine a few blocks (RandomX sidecar)
docker compose run --rm miner
# faucet (treasury spends from ceremony TLT key; mint RPC off)
docker compose up faucet
```

Host RPC: `http://127.0.0.1:8545/rpc`. Seeder: `http://127.0.0.1:18080`.
Faucet: `http://127.0.0.1:18081`.

Default compose clears `AGORA_GENESIS_FILE` and sets
`AGORA_TRIDENT_GENESIS_FILE` to the ceremony artifact. Shared nodes leave
`AGORA_RPC_ALLOW_FUND` unset (no mint RPCs).

### Historical frozen v2 TLT

```bash
docker compose --profile legacy-v2 up --build seeder legacy-node-a
```

Host RPC for that profile: `http://127.0.0.1:8645/rpc`. Legacy peers never
finalize (no OVL/DRC genesis validators).

### Experimental mesh (pre-ceremony lab)

```bash
docker compose --profile experimental-trident up --build seeder experimental-trident-a
```

Host RPC: `http://127.0.0.1:8555/rpc`. Distinct
`chain_id` (`agora-trident-experimental-testnet-1`). Not ceremony-final.

## Local host demonstration (this tree)

### M3 closing path (required): ceremony genesis + RandomX + RocksDB

Milestone **M3** (Public testnet declaration) closes when this path is green.
Needs `cmake`, `g++`/`clang`, and `libstdc++` (see `.cargo/config.toml`).
One-shot:

```bash
./scripts/public_trident_mesh.sh prove
```

That builds `agora-node` / `agora-miner-sidecar` / `agora-dns-seeder` /
`agora-testnet-faucet` with **default features** (`rocksdb` + `randomx`),
boots the ceremony mesh, asserts mint RPC is off, then runs:

| Step | What it proves |
| --- | --- |
| Backend assert | RocksDB datadir, `pow=randomx`, `chain_id=agora-trident-testnet-1` |
| Mint off | `agora_fundAddress` rejected without `AGORA_RPC_ALLOW_FUND` |
| `smoke-tx` | TLT spend A→B mempool gossip |
| `smoke-accounts` | OVL + DRC account transfers enter the template lane |
| `smoke-ibd` | RandomX mine past artifact `pow_work_threshold` (8) + tip converge |
| `smoke-accounts-confirm` | Recipient balances show confirmed OVL/DRC account path |
| `smoke-finality` | OVL+DRC checkpoint attest → `Finalized` on both nodes |

Manual equivalent:

```bash
./scripts/public_trident_mesh.sh build
./scripts/public_trident_mesh.sh wipe
./scripts/public_trident_mesh.sh seeder          # terminal 0
./scripts/public_trident_mesh.sh node-a          # terminal 1
# wait until A is listening, then:
AGORA_BOOTSTRAP=/ip4/127.0.0.1/tcp/16131/p2p/<node-a-peerid> \
  ./scripts/public_trident_mesh.sh node-b        # terminal 2
./scripts/public_trident_mesh.sh wait-peers
./scripts/public_trident_mesh.sh smoke-tx
./scripts/public_trident_mesh.sh smoke-accounts
./scripts/public_trident_mesh.sh smoke-ibd
./scripts/public_trident_mesh.sh smoke-accounts-confirm
./scripts/public_trident_mesh.sh smoke-finality
./scripts/public_trident_mesh.sh faucet          # optional treasury faucet
```

### M1 Experimental mesh (still available)

```bash
./scripts/experimental_trident_mesh.sh smoke-all
```

Uses `trident.experimental.public-testnet.json`. Does not close M3.

### M2 Ceremony freeze prove

```bash
./scripts/trident_ceremony_freeze.sh prove
```

Freeze-ready + live `TridentHeader` state-root match. Prerequisite for M3.

#### Lab-only fallback (does **not** close M3)

`--no-default-features` uses portable `$AGORA_DATA/portable/state.bin` and the
SHA-256 RandomX hasher fallback when `rust-randomx` cannot link. Opt in
explicitly:

```bash
AGORA_ALLOW_SHA256_FALLBACK=1 ./scripts/public_trident_mesh.sh build
```

## Multi-host bootstrap

1. Run a seeder on a public IP (`AGORA_SEEDER_BIND=0.0.0.0:18080`). Set `AGORA_SEEDER_TOKEN` so `POST /peers` requires Bearer auth.
2. Start node-a with:
   - `AGORA_LISTEN=/ip4/0.0.0.0/tcp/16111`
   - `AGORA_DNS_SEEDER=http://<seeder-host>:18080`
   - `AGORA_RPC_ALLOW_PUBLIC_BIND=1`
   - `AGORA_TRIDENT_GENESIS_FILE=/path/to/trident.testnet.genesis.json`
   - Clear `AGORA_GENESIS_FILE`
   - Prefer `AGORA_RPC_TOKEN=<secret>` on any non-loopback RPC
   - Do **not** set `AGORA_RPC_ALLOW_FUND` on shared peers
3. Peers dial the seeder phonebook (HTTP JSON), then gossip + headers-first IBD.
4. Publish the seeder URL and ceremony genesis hash in release notes.

TLS: terminate HTTPS for RPC with a reverse proxy (Caddy/nginx); keep node bind
on localhost or a private interface behind the proxy. P2P remains libp2p TCP.

## PoW policy (A6)

| Network | Algorithm | Notes |
| --- | --- | --- |
| Public testnet / mainnet (planned) | **RandomX only** | `AGORA_POW_ALGO` ignored; no silent SHA-256 / kHeavyHash fallback |
| Experimental / lab | RandomX default | SHA-256 hasher only with explicit `AGORA_ALLOW_SHA256_FALLBACK=1` |
| Dev | RandomX default; kHeavyHash via env | Lab / stratum experiments |

## Faucet policy (A7)

- **Public Trident default:** `AGORA_FAUCET_MODE=treasury` +
  `AGORA_FAUCET_SECRET_HEX` from ceremony operator secrets (TLT) —
  signed spends from the genesis TLT allocation. No mint RPC.
- **Legacy v2:** `AGORA_FAUCET_MODE=treasury` + BIP-44
  `AGORA_FAUCET_MNEMONIC` (default = testnet premine `abandon … about`).
- Lab opt-in mint: `AGORA_FAUCET_MODE=mint` + node `AGORA_RPC_ALLOW_FUND=1`
  (never on shared Public testnet).
- Cap with `AGORA_FAUCET_MAX_TOTAL`. Keep `agora_fundAddress` off on mainnet
  (already hard-disabled).

## Orphans

Orphan bodies persist under Warm `orphan/*` and reload on restart so IBD can continue
after a bounce.

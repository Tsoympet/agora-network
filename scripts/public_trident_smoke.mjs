#!/usr/bin/env node
/**
 * Public Trident testnet mesh smoke (ceremony-owned operator secrets).
 *
 * Loads OVL/DRC/TLT secrets from
 *   docs/genesis/ceremony-testnet.operator-secrets.json
 * or AGORA_CEREMONY_SECRETS_FILE / AGORA_CEREMONY_{OVL,DRC,TLT}_SECRET.
 *
 * Does not embed 0xb1/0xb2/0xb3 lab fill keys.
 */
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import { createLightClient } from "../apps/shared/light-client/rpc.ts";
import { accountFromSecretHex, sendTransferFromAccount } from "../apps/shared/light-client/wallet.ts";
import { sendAccountTransferFromSecret } from "../apps/shared/light-client/typed-lanes.ts";
import { sendCheckpointAttestation } from "../apps/shared/light-client/typed-lanes-finality.ts";

const HERE = dirname(fileURLToPath(import.meta.url));
const ROOT = join(HERE, "..");
const EXPECTED_CHAIN_ID = "agora-trident-testnet-1";

function loadSecrets() {
  const path =
    process.env.AGORA_CEREMONY_SECRETS_FILE ||
    join(ROOT, "docs/genesis/ceremony-testnet.operator-secrets.json");
  let file = {};
  try {
    file = JSON.parse(readFileSync(path, "utf8"));
  } catch (e) {
    if (!process.env.AGORA_CEREMONY_OVL_SECRET) {
      throw new Error(
        `missing ceremony secrets at ${path} (or set AGORA_CEREMONY_{OVL,DRC,TLT}_SECRET): ${e}`,
      );
    }
  }
  const ovl = process.env.AGORA_CEREMONY_OVL_SECRET || file.ovl?.secret_hex;
  const drc = process.env.AGORA_CEREMONY_DRC_SECRET || file.drc?.secret_hex;
  const tlt = process.env.AGORA_CEREMONY_TLT_SECRET || file.tlt?.secret_hex;
  if (!ovl || !drc || !tlt) {
    throw new Error("ceremony secrets incomplete (need OVL, DRC, TLT secret_hex)");
  }
  // Refuse retired M2 lab fill keys.
  for (const [name, hex] of [
    ["OVL", ovl],
    ["DRC", drc],
    ["TLT", tlt],
  ]) {
    const lower = hex.toLowerCase();
    if (/^(b1){32}$/.test(lower) || /^(b2){32}$/.test(lower) || /^(b3){32}$/.test(lower)) {
      throw new Error(`${name} secret is retired M2 lab fill (0xb*); use ceremony-owned keys`);
    }
    if (/^(a1){32}$/.test(lower) || /^(a2){32}$/.test(lower) || /^(a3){32}$/.test(lower)) {
      throw new Error(`${name} secret is Experimental mesh fill (0xa*); use ceremony-owned keys`);
    }
  }
  return { ovl, drc, tlt, path };
}

const secrets = loadSecrets();
const TLT_SECRET = secrets.tlt;
const OVL_SECRET = secrets.ovl;
const DRC_SECRET = secrets.drc;

const rpcA = process.env.AGORA_RPC_A || "http://127.0.0.1:8565/rpc";
const rpcB = process.env.AGORA_RPC_B || "http://127.0.0.1:8566/rpc";
const timeoutSecs = Number(process.env.AGORA_SMOKE_TIMEOUT_SECS || 60);
const amount = Number(process.env.AGORA_SMOKE_AMOUNT || 1);
const fee = Number(process.env.AGORA_SMOKE_FEE || 1);
const allowSha256Fallback = process.env.AGORA_ALLOW_SHA256_FALLBACK === "1";

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function rpcCall(url, method, params = []) {
  const res = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ id: 1, method, params }),
  });
  if (!res.ok) throw new Error(`${method} HTTP ${res.status}`);
  const body = await res.json();
  if (body.error) throw new Error(`${method}: ${JSON.stringify(body.error)}`);
  return body.result;
}

async function assertBackend() {
  const clientA = createLightClient({ rpcUrl: rpcA });
  const info = await clientA.getNodeInfo();
  console.log(
    `node-a genesis=${info.genesis_hash} chain_id=${info.chain_id} pow=${info.pow_algorithm} bits=${info.bits}`,
  );
  console.log(`ceremony secrets loaded from ${secrets.path || "env"}`);
  if (info.pow_algorithm !== "randomx") {
    throw new Error(`expected pow_algorithm=randomx, got ${info.pow_algorithm}`);
  }
  if (info.chain_id !== EXPECTED_CHAIN_ID) {
    throw new Error(`unexpected chain_id ${info.chain_id}; expected ${EXPECTED_CHAIN_ID}`);
  }
  if (allowSha256Fallback) {
    console.log("assert-backend OK (SHA-256 fallback explicitly allowed; does not close M3)");
  } else {
    console.log("assert-backend OK (RandomX policy + ceremony chain_id)");
  }
}

async function smokeTx() {
  await assertBackend();
  const from = accountFromSecretHex(TLT_SECRET, "testnet");
  const to = accountFromSecretHex(OVL_SECRET, "testnet");
  console.log(`from  ${from.addressBech32} ${from.addressHex}`);
  console.log(`to    ${to.addressBech32}`);
  console.log(`rpc A ${rpcA}`);
  console.log(`rpc B ${rpcB}`);

  const clientA = createLightClient({ rpcUrl: rpcA });
  const clientB = createLightClient({ rpcUrl: rpcB });

  const { tx_id } = await sendTransferFromAccount(clientA, {
    secretHex: TLT_SECRET,
    toAddressHex: to.addressHex,
    amount,
    fee,
    network: "testnet",
  });
  console.log(`submitted on A: ${tx_id}`);

  const deadline = Date.now() + timeoutSecs * 1000;
  while (Date.now() < deadline) {
    const lookup = await clientB.getTransaction(tx_id);
    let inPool = false;
    try {
      const pool = await clientB.getMempool(128);
      inPool = pool.transactions.some((t) => t.tx_id === tx_id);
      console.log(`  B status=${lookup.status} in_pool=${inPool} count=${pool.count}`);
    } catch {
      console.log(`  B status=${lookup.status} mempool=n/a`);
    }
    if (lookup.status === "pending" || inPool) {
      console.log(`tx gossip OK — ${tx_id} pending on B`);
      return;
    }
    await sleep(1000);
  }
  throw new Error(`timed out waiting for ${tx_id} on B`);
}

async function smokeAccounts() {
  await assertBackend();
  const clientA = createLightClient({ rpcUrl: rpcA });
  const ovl = accountFromSecretHex(OVL_SECRET, "testnet");
  const drc = accountFromSecretHex(DRC_SECRET, "testnet");
  const tlt = accountFromSecretHex(TLT_SECRET, "testnet");

  const beforeOvl = await clientA.getAccountBalances(ovl.addressHex);
  const beforeDrc = await clientA.getAccountBalances(drc.addressHex);
  const beforeTlt = await clientA.getAccountBalances(tlt.addressHex);
  console.log(
    `balances before OVL=${beforeOvl.ovl.balance}@${beforeOvl.ovl.nonce} DRC=${beforeDrc.drc.balance}@${beforeDrc.drc.nonce} recv_ovl=${beforeTlt.ovl.balance} recv_drc=${beforeTlt.drc.balance}`,
  );
  if (beforeOvl.ovl.balance < amount + fee) {
    throw new Error(`OVL sender underfunded (${beforeOvl.ovl.balance})`);
  }
  if (beforeDrc.drc.balance < amount + fee) {
    throw new Error(`DRC sender underfunded (${beforeDrc.drc.balance})`);
  }

  const ovlSend = await sendAccountTransferFromSecret(clientA, {
    secretHex: OVL_SECRET,
    asset: "OVL",
    toAddress: tlt.addressBech32,
    amount,
    fee,
    network: "testnet",
  });
  console.log(`OVL account transfer submitted: ${ovlSend.id}`);
  const drcSend = await sendAccountTransferFromSecret(clientA, {
    secretHex: DRC_SECRET,
    asset: "DRC",
    toAddress: tlt.addressBech32,
    amount,
    fee,
    network: "testnet",
  });
  console.log(`DRC account transfer submitted: ${drcSend.id}`);

  const deadline = Date.now() + timeoutSecs * 1000;
  while (Date.now() < deadline) {
    const template = await rpcCall(rpcA, "agora_getBlockTemplate", []);
    const lanes = template.account_transfers || template.block?.account_transfers || [];
    const ovlHit = lanes.some(
      (tx) => ovlSend.built.tx.nonce === tx.nonce && (tx.asset === "OVL" || tx.asset === 1),
    );
    const drcHit = lanes.some(
      (tx) => drcSend.built.tx.nonce === tx.nonce && (tx.asset === "DRC" || tx.asset === 2),
    );
    console.log(`  template account_transfers=${lanes.length} ovl=${ovlHit} drc=${drcHit}`);
    if (ovlHit && drcHit) {
      console.log("OVL/DRC account path OK — both transfers in node-a template");
      return;
    }
    await sleep(1000);
  }
  throw new Error("timed out waiting for OVL/DRC account transfers in template");
}

async function smokeAccountsConfirm() {
  const clientA = createLightClient({ rpcUrl: rpcA });
  const tlt = accountFromSecretHex(TLT_SECRET, "testnet");
  const after = await clientA.getAccountBalances(tlt.addressHex);
  console.log(
    `recipient after mine ovl=${after.ovl.balance} drc=${after.drc.balance} tlt=${after.tlt.balance}`,
  );
  if (after.ovl.balance < amount) {
    throw new Error(`OVL account path not confirmed on recipient (ovl=${after.ovl.balance})`);
  }
  if (after.drc.balance < amount) {
    throw new Error(`DRC account path not confirmed on recipient (drc=${after.drc.balance})`);
  }
  console.log("OVL/DRC account confirmation OK");
}

async function smokeFinality() {
  await assertBackend();
  const clientA = createLightClient({ rpcUrl: rpcA });
  const clientB = createLightClient({ rpcUrl: rpcB });
  const tips = await clientA.getDagTips();
  if (!tips.length) throw new Error("node-a has no tips");
  const tip = tips[0];
  console.log(`attesting tip ${tip}`);
  const before = await clientA.getFinality(tip);
  console.log(
    `before state=${before.state} pow=${before.pow_work_met} blue_score=${before.blue_score} finalized=${before.finalized} body=${Boolean(before.body)}`,
  );
  if (!before.body) {
    throw new Error("getFinality missing checkpoint body — cannot sign");
  }
  if (!before.pow_work_met) {
    throw new Error(
      `PoW work threshold not met (blue_score=${before.blue_score}); mine ≥ artifact pow_work_threshold first`,
    );
  }

  const ovl = await sendCheckpointAttestation(clientA, {
    secretHex: OVL_SECRET,
    set: "OVL",
    blockHash: tip,
    network: "testnet",
  });
  console.log(`OVL attestation: state=${ovl.state} finalized=${ovl.finalized}`);
  const drc = await sendCheckpointAttestation(clientA, {
    secretHex: DRC_SECRET,
    set: "DRC",
    blockHash: tip,
    network: "testnet",
  });
  console.log(`DRC attestation: state=${drc.state} finalized=${drc.finalized}`);

  const deadline = Date.now() + timeoutSecs * 1000;
  while (Date.now() < deadline) {
    const fa = await clientA.getFinality(tip);
    let fb;
    try {
      fb = await clientB.getFinality(tip);
    } catch {
      fb = null;
    }
    console.log(
      `  A finalized=${fa.finalized} state=${fa.state} | B finalized=${fb?.finalized ?? "n/a"} state=${fb?.state ?? "?"}`,
    );
    if (fa.finalized && fb?.finalized) {
      console.log("dual-PoS finality OK on both nodes");
      return;
    }
    await sleep(1000);
  }
  const fa = await clientA.getFinality(tip);
  throw new Error(
    `finality did not complete (A state=${fa.state} pow=${fa.pow_work_met} finalized=${fa.finalized})`,
  );
}

const cmd = process.argv[2] || "tx";
if (cmd === "tx") {
  await smokeTx();
} else if (cmd === "accounts") {
  await smokeAccounts();
} else if (cmd === "accounts-confirm") {
  await smokeAccountsConfirm();
} else if (cmd === "finality") {
  await smokeFinality();
} else if (cmd === "assert-backend") {
  await assertBackend();
} else {
  throw new Error(`unknown smoke command: ${cmd}`);
}

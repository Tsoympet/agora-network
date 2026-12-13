/**
 * Device-local signed civic proposal + Ecclesia ballot envelopes.
 * Vote weight is NOT signed into the envelope — the node derives it from
 * live TLT UTXOs at apply time (quadratic after whale cap).
 */

import { addressHrpForNetwork, encodeAddress } from "./address.ts";
import type { LightClient } from "./rpc.ts";
import {
  accountFromMnemonic,
  bytesToHex,
  concat,
  encodeString,
  hexToBytes,
  jsonAddress,
  jsonBytes,
  nodeBinding,
  parseRecipient,
  requireAddress,
  requireHash,
  signBound,
  u32,
  u64,
  u8,
  type BuiltTypedEnvelope,
} from "./typed-lanes.ts";
import { chainIdForNetwork } from "./wallet.ts";

export const CIVIC_PROPOSAL_DOMAIN = new TextEncoder().encode(
  "agora-civic-proposal-v1",
);
export const CIVIC_VOTE_DOMAIN = new TextEncoder().encode(
  "agora-civic-vote-v1",
);

export const CIVIC_MIN_VOTING_PERIOD_MS = 3_600_000;
export const CIVIC_PROPOSAL_KINDS = ["TextSignal"] as const;
export type CivicProposalKindName = (typeof CIVIC_PROPOSAL_KINDS)[number];

export const CIVIC_VOTE_CHOICES = [
  "Yes",
  "No",
  "Abstain",
  "NoWithVeto",
] as const;
export type CivicVoteChoiceName = (typeof CIVIC_VOTE_CHOICES)[number];

export function civicProposalKindDiscriminant(
  kind: CivicProposalKindName,
): number {
  const index = CIVIC_PROPOSAL_KINDS.indexOf(kind);
  if (index < 0) throw new Error(`unknown civic proposal kind ${kind}`);
  return index;
}

export function civicVoteChoiceDiscriminant(choice: CivicVoteChoiceName): number {
  const index = CIVIC_VOTE_CHOICES.indexOf(choice);
  if (index < 0) throw new Error(`unknown civic vote choice ${choice}`);
  return index;
}

export function encodeCivicProposalBody(fields: {
  version: number;
  author: Uint8Array;
  title: string;
  summaryHash: Uint8Array;
  kind: CivicProposalKindName;
  votingPeriodMs: number | bigint;
  nonce: number | bigint;
}): Uint8Array {
  return concat([
    u32(fields.version),
    requireAddress(fields.author),
    encodeString(fields.title),
    requireHash(fields.summaryHash),
    u8(civicProposalKindDiscriminant(fields.kind)),
    u64(fields.votingPeriodMs),
    u64(fields.nonce),
  ]);
}

export function encodeCivicVoteBody(fields: {
  version: number;
  voter: Uint8Array;
  proposalId: Uint8Array;
  choice: CivicVoteChoiceName;
  nonce: number | bigint;
}): Uint8Array {
  return concat([
    u32(fields.version),
    requireAddress(fields.voter),
    requireHash(fields.proposalId),
    u8(civicVoteChoiceDiscriminant(fields.choice)),
    u64(fields.nonce),
  ]);
}

export async function buildSignedCivicProposal(options: {
  mnemonic: string;
  accountIndex?: number;
  network?: string;
  genesisHash: string;
  chainId?: string;
  title: string;
  summaryHash: string;
  kind?: CivicProposalKindName;
  votingPeriodMs?: number;
  nonce: number;
}): Promise<BuiltTypedEnvelope> {
  const network = options.network ?? "mainnet";
  const account = accountFromMnemonic(
    options.mnemonic,
    network,
    options.accountIndex ?? 0,
  );
  const author = parseRecipient(account.addressHex, network).bytes;
  const chainId = options.chainId ?? chainIdForNetwork(network);
  const summaryHash = requireHash(hexToBytes(options.summaryHash));
  const kind = options.kind ?? "TextSignal";
  const votingPeriodMs = options.votingPeriodMs ?? CIVIC_MIN_VOTING_PERIOD_MS;
  const body = encodeCivicProposalBody({
    version: 1,
    author,
    title: options.title,
    summaryHash,
    kind,
    votingPeriodMs,
    nonce: options.nonce,
  });
  const signed = await signBound(
    account.secretKey,
    CIVIC_PROPOSAL_DOMAIN,
    chainId,
    options.genesisHash,
    body,
  );
  const tx = {
    version: 1,
    author: jsonAddress(author),
    title: options.title,
    summary_hash: jsonBytes(summaryHash),
    kind,
    voting_period_ms: votingPeriodMs,
    nonce: options.nonce,
    public_key: jsonBytes(signed.publicKey),
    signature: jsonBytes(signed.signature),
  };
  return {
    tx,
    from: account.addressHex,
    fromBech32: account.addressBech32,
    to: bytesToHex(author),
    toBech32: encodeAddress(bytesToHex(author), addressHrpForNetwork(network)),
    amount: 0,
    fee: 0,
    signingBytes: signed.signingBytes,
  };
}

export async function buildSignedCivicVote(options: {
  mnemonic: string;
  accountIndex?: number;
  network?: string;
  genesisHash: string;
  chainId?: string;
  proposalId: string;
  choice: CivicVoteChoiceName;
  nonce: number;
}): Promise<BuiltTypedEnvelope> {
  const network = options.network ?? "mainnet";
  const account = accountFromMnemonic(
    options.mnemonic,
    network,
    options.accountIndex ?? 0,
  );
  const voter = parseRecipient(account.addressHex, network).bytes;
  const chainId = options.chainId ?? chainIdForNetwork(network);
  const proposalId = requireHash(hexToBytes(options.proposalId));
  const body = encodeCivicVoteBody({
    version: 1,
    voter,
    proposalId,
    choice: options.choice,
    nonce: options.nonce,
  });
  const signed = await signBound(
    account.secretKey,
    CIVIC_VOTE_DOMAIN,
    chainId,
    options.genesisHash,
    body,
  );
  const tx = {
    version: 1,
    voter: jsonAddress(voter),
    proposal_id: jsonBytes(proposalId),
    choice: options.choice,
    nonce: options.nonce,
    public_key: jsonBytes(signed.publicKey),
    signature: jsonBytes(signed.signature),
  };
  return {
    tx,
    from: account.addressHex,
    fromBech32: account.addressBech32,
    to: bytesToHex(voter),
    toBech32: encodeAddress(bytesToHex(voter), addressHrpForNetwork(network)),
    amount: 0,
    fee: 0,
    signingBytes: signed.signingBytes,
  };
}

export async function sendCivicProposal(
  client: LightClient,
  options: {
    mnemonic: string;
    accountIndex?: number;
    network?: string;
    title: string;
    summaryHash: string;
    kind?: CivicProposalKindName;
    votingPeriodMs?: number;
    nonce?: number;
  },
): Promise<{ id: string; built: BuiltTypedEnvelope }> {
  const network = options.network ?? "mainnet";
  const bind = await nodeBinding(client, network);
  const account = accountFromMnemonic(
    options.mnemonic,
    bind.network,
    options.accountIndex ?? 0,
  );
  const nonce =
    options.nonce ?? (await client.getCivicAuthorNonce(account.addressHex)).nonce;
  const built = await buildSignedCivicProposal({
    ...options,
    nonce,
    genesisHash: bind.genesisHash,
    chainId: bind.chainId,
    network: bind.network,
  });
  const submitted = await client.submitCivicProposal(built.tx);
  return { id: submitted.proposal_id, built };
}

export async function sendCivicVote(
  client: LightClient,
  options: {
    mnemonic: string;
    accountIndex?: number;
    network?: string;
    proposalId: string;
    choice: CivicVoteChoiceName;
    nonce?: number;
  },
): Promise<{ id: string; built: BuiltTypedEnvelope }> {
  const network = options.network ?? "mainnet";
  const bind = await nodeBinding(client, network);
  const account = accountFromMnemonic(
    options.mnemonic,
    bind.network,
    options.accountIndex ?? 0,
  );
  const nonce =
    options.nonce ?? (await client.getCivicVoterNonce(account.addressHex)).nonce;
  const built = await buildSignedCivicVote({
    ...options,
    nonce,
    genesisHash: bind.genesisHash,
    chainId: bind.chainId,
    network: bind.network,
  });
  const submitted = await client.submitCivicVote(built.tx);
  return { id: submitted.vote_id, built };
}

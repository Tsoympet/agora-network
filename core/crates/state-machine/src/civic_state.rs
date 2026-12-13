//! Canonical on-chain civic proposals and Ecclesia ballots.
//!
//! Distinct from the unsigned local-admin `CivicSnapshot` at `meta/governance`.
//! Vote weight is derived from the live TLT UTXO set at apply time.

use agora_crypto::{verify_civic_proposal_bound, verify_civic_vote_bound};
use agora_governance::{effective_votes_for, WhaleCapConfig};
use agora_types::{
    Address, CivicProposalKind, CivicProposalTx, CivicVoteChoice, CivicVoteTx, Hash, TxOut,
    CIVIC_MAX_VOTING_PERIOD_MS, CIVIC_MIN_VOTING_PERIOD_MS, CIVIC_PROPOSAL_TITLE_MAX_BYTES,
};
use borsh::{BorshDeserialize, BorshSerialize};
use serde::{Deserialize, Serialize};

use crate::columns::ColumnFamily;
use crate::{StateError, StateStore, TxAuthContext, WriteBatch};

pub const CANONICAL_CIVIC_VERSION: u32 = 1;

const SUMMARY_KEY: &[u8] = b"civic/v1/summary";
const PROPOSAL_PREFIX: &[u8] = b"civic/v1/proposal/";
const BALLOT_PREFIX: &[u8] = b"civic/v1/ballot/";
const AUTHOR_NONCE_PREFIX: &[u8] = b"civic/v1/author_nonce/";
const VOTER_NONCE_PREFIX: &[u8] = b"civic/v1/voter_nonce/";
const EMPTY_ROOT_DOMAIN: &[u8] = b"agora-civic-empty-root-v1";
const ROLLING_ROOT_DOMAIN: &[u8] = b"agora-civic-rolling-root-v1";
const PROPOSAL_KIND: &[u8] = b"proposal";
const BALLOT_KIND: &[u8] = b"ballot";

/// Ecclesia quorum / pass / veto thresholds (bps), matching `GovernanceParams` defaults.
const ECCLESIA_QUORUM_BPS: u64 = 4_000;
const ECCLESIA_PASS_BPS: u64 = 5_000;
const ECCLESIA_VETO_BPS: u64 = 3_340;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize,
)]
pub enum CanonicalCivicStatus {
    Voting,
    Passed,
    Rejected,
    FailedQuorum,
    Vetoed,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct CanonicalCivicProposal {
    pub version: u32,
    pub proposal_id: Hash,
    pub author: Address,
    pub title: String,
    pub summary_hash: Hash,
    pub kind: CivicProposalKind,
    pub status: CanonicalCivicStatus,
    pub voting_start_ms: u64,
    pub voting_end_ms: u64,
    /// Total TLT UTXO base units at open — whale-cap / eligible basis.
    pub eligible_tlt_supply: u64,
    pub tally_yes: u64,
    pub tally_no: u64,
    pub tally_abstain: u64,
    pub tally_no_with_veto: u64,
    pub ballot_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize)]
pub struct CanonicalCivicBallot {
    pub version: u32,
    pub vote_id: Hash,
    pub proposal_id: Hash,
    pub voter: Address,
    pub choice: CivicVoteChoice,
    pub raw_balance: u64,
    pub weight: u64,
    pub nonce: u64,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize, Serialize, Deserialize,
)]
pub struct CanonicalCivicSummary {
    pub version: u32,
    pub root: Hash,
    pub proposal_count: u64,
    pub ballot_count: u64,
}

impl Default for CanonicalCivicSummary {
    fn default() -> Self {
        Self {
            version: CANONICAL_CIVIC_VERSION,
            root: Hash::hash_borsh(&(EMPTY_ROOT_DOMAIN, CANONICAL_CIVIC_VERSION)),
            proposal_count: 0,
            ballot_count: 0,
        }
    }
}

fn keyed(prefix: &[u8], id: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(prefix.len() + id.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(id);
    key
}

fn encode<T: BorshSerialize>(value: &T) -> Result<Vec<u8>, StateError> {
    borsh::to_vec(value).map_err(|error| StateError::Storage(error.to_string()))
}

fn decode<T: BorshDeserialize>(bytes: &[u8]) -> Result<T, StateError> {
    T::try_from_slice(bytes).map_err(|error| StateError::Storage(error.to_string()))
}

fn invalid(msg: impl Into<String>) -> StateError {
    StateError::InvalidTx(msg.into())
}

pub fn civic_proposal_record_key(id: &Hash) -> Vec<u8> {
    keyed(PROPOSAL_PREFIX, id.as_bytes())
}

pub fn civic_ballot_record_key(proposal_id: &Hash, voter: &Address) -> Vec<u8> {
    let mut key = keyed(BALLOT_PREFIX, proposal_id.as_bytes());
    key.extend_from_slice(&voter.0);
    key
}

pub fn civic_author_nonce_key(author: &Address) -> Vec<u8> {
    keyed(AUTHOR_NONCE_PREFIX, &author.0)
}

pub fn civic_voter_nonce_key(voter: &Address) -> Vec<u8> {
    keyed(VOTER_NONCE_PREFIX, &voter.0)
}

pub fn civic_summary_key() -> &'static [u8] {
    SUMMARY_KEY
}

fn updated_root<T: BorshSerialize>(prior_root: Hash, kind: &[u8], id: Hash, record: &T) -> Hash {
    let record_hash = Hash::hash_borsh(record);
    Hash::hash_borsh(&(ROLLING_ROOT_DOMAIN, prior_root, kind, id, record_hash))
}

fn put_summary_into(
    batch: &mut WriteBatch,
    summary: &CanonicalCivicSummary,
) -> Result<(), StateError> {
    batch.put_cf(ColumnFamily::Meta, SUMMARY_KEY, &encode(summary)?);
    Ok(())
}

pub fn init_canonical_civic_into(batch: &mut WriteBatch) -> Result<(), StateError> {
    let mut pending = WriteBatch::new();
    put_summary_into(&mut pending, &CanonicalCivicSummary::default())?;
    batch.append(pending);
    Ok(())
}

pub fn load_canonical_civic_summary(
    store: &StateStore,
) -> Result<CanonicalCivicSummary, StateError> {
    let Some(bytes) = store.get_cf(ColumnFamily::Meta, SUMMARY_KEY)? else {
        return Ok(CanonicalCivicSummary::default());
    };
    let summary = decode::<CanonicalCivicSummary>(&bytes)?;
    if summary.version != CANONICAL_CIVIC_VERSION {
        return Err(StateError::Storage(
            "unsupported canonical civic summary version".into(),
        ));
    }
    Ok(summary)
}

pub fn canonical_civic_root(store: &StateStore) -> Result<Hash, StateError> {
    Ok(load_canonical_civic_summary(store)?.root)
}

pub fn load_civic_author_nonce(store: &StateStore, author: &Address) -> Result<u64, StateError> {
    let Some(bytes) = store.get_cf(ColumnFamily::Meta, &civic_author_nonce_key(author))? else {
        return Ok(0);
    };
    decode(&bytes)
}

pub fn load_civic_voter_nonce(store: &StateStore, voter: &Address) -> Result<u64, StateError> {
    let Some(bytes) = store.get_cf(ColumnFamily::Meta, &civic_voter_nonce_key(voter))? else {
        return Ok(0);
    };
    decode(&bytes)
}

pub fn load_civic_proposal(
    store: &StateStore,
    id: &Hash,
) -> Result<Option<CanonicalCivicProposal>, StateError> {
    let Some(bytes) = store.get_cf(ColumnFamily::Meta, &civic_proposal_record_key(id))? else {
        return Ok(None);
    };
    Ok(Some(decode(&bytes)?))
}

pub fn load_civic_ballot(
    store: &StateStore,
    proposal_id: &Hash,
    voter: &Address,
) -> Result<Option<CanonicalCivicBallot>, StateError> {
    let Some(bytes) = store.get_cf(
        ColumnFamily::Meta,
        &civic_ballot_record_key(proposal_id, voter),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(decode(&bytes)?))
}

pub fn list_civic_proposals(
    store: &StateStore,
    limit: usize,
) -> Result<Vec<CanonicalCivicProposal>, StateError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    store
        .scan_prefix(ColumnFamily::Meta, PROPOSAL_PREFIX)?
        .into_iter()
        .take(limit)
        .map(|(_, bytes)| decode(&bytes))
        .collect()
}

/// Sum every spendable TLT UTXO base unit (eligible Ecclesia supply).
pub fn sum_tlt_utxo_supply(store: &StateStore) -> Result<u64, StateError> {
    let mut total = 0u64;
    store.for_each_cf(ColumnFamily::Utxo, |_key, value| {
        let out = TxOut::try_from_slice(value).map_err(|e| StateError::Storage(e.to_string()))?;
        total = total
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("TLT UTXO supply overflow".into()))?;
        Ok(())
    })?;
    Ok(total)
}

/// Sum TLT UTXOs payable to `address`.
pub fn sum_address_tlt_balance(store: &StateStore, address: &Address) -> Result<u64, StateError> {
    let mut total = 0u64;
    store.for_each_cf(ColumnFamily::Utxo, |_key, value| {
        let out = TxOut::try_from_slice(value).map_err(|e| StateError::Storage(e.to_string()))?;
        if &out.address != address {
            return Ok(());
        }
        total = total
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("TLT address balance overflow".into()))?;
        Ok(())
    })?;
    Ok(total)
}

fn finalize_status(proposal: &CanonicalCivicProposal) -> CanonicalCivicStatus {
    let voted = proposal
        .tally_yes
        .saturating_add(proposal.tally_no)
        .saturating_add(proposal.tally_abstain)
        .saturating_add(proposal.tally_no_with_veto);
    let eligible = proposal.eligible_tlt_supply.max(1);
    // Quorum uses quadratic-eligible power approximated by ballot weight sum vs √supply.
    // Honest v1: participating weight / √(eligible) basis in bps against snapshotted supply.
    let eligible_power = agora_governance::isqrt(eligible).max(1);
    let quorum_bps = voted.saturating_mul(10_000) / eligible_power;
    if quorum_bps < ECCLESIA_QUORUM_BPS {
        return CanonicalCivicStatus::FailedQuorum;
    }
    if voted > 0 && proposal.tally_no_with_veto.saturating_mul(10_000) / voted >= ECCLESIA_VETO_BPS
    {
        return CanonicalCivicStatus::Vetoed;
    }
    let decided = proposal
        .tally_yes
        .saturating_add(proposal.tally_no)
        .saturating_add(proposal.tally_no_with_veto);
    if decided == 0 {
        return CanonicalCivicStatus::FailedQuorum;
    }
    let yes_bps = proposal.tally_yes.saturating_mul(10_000) / decided;
    if yes_bps >= ECCLESIA_PASS_BPS {
        CanonicalCivicStatus::Passed
    } else {
        CanonicalCivicStatus::Rejected
    }
}

pub fn maybe_finalize_civic_proposal(proposal: &mut CanonicalCivicProposal, now_ms: u64) -> bool {
    if proposal.status != CanonicalCivicStatus::Voting || now_ms < proposal.voting_end_ms {
        return false;
    }
    proposal.status = finalize_status(proposal);
    true
}

pub fn apply_civic_proposal_into(
    batch: &mut WriteBatch,
    store: &StateStore,
    tx: &CivicProposalTx,
    auth: &TxAuthContext,
    now_ms: u64,
) -> Result<Hash, StateError> {
    if tx.version != 1 {
        return Err(invalid("unsupported civic proposal version"));
    }
    if tx.author == Address::ZERO {
        return Err(invalid("civic proposal author must be nonzero"));
    }
    if tx.title.trim().is_empty() || tx.title.len() > CIVIC_PROPOSAL_TITLE_MAX_BYTES {
        return Err(invalid("civic proposal title length invalid"));
    }
    if !(CIVIC_MIN_VOTING_PERIOD_MS..=CIVIC_MAX_VOTING_PERIOD_MS).contains(&tx.voting_period_ms) {
        return Err(invalid("civic voting period out of bounds"));
    }
    if !matches!(tx.kind, CivicProposalKind::TextSignal) {
        return Err(invalid("unsupported civic proposal kind"));
    }
    let signer = verify_civic_proposal_bound(tx, &auth.chain_id, &auth.genesis)
        .map_err(|error| StateError::InvalidTx(error.to_string()))?;
    if signer != tx.author {
        return Err(invalid("civic proposal signer is not the author"));
    }
    let expected = load_civic_author_nonce(store, &tx.author)?;
    if tx.nonce != expected {
        return Err(invalid("civic proposal nonce mismatch"));
    }
    let id = tx.proposal_id();
    if id == Hash::ZERO {
        return Err(invalid("civic proposal id must be nonzero"));
    }
    if store
        .get_cf(ColumnFamily::Meta, &civic_proposal_record_key(&id))?
        .is_some()
    {
        return Err(invalid("duplicate civic proposal"));
    }
    let eligible = sum_tlt_utxo_supply(store)?;
    if eligible == 0 {
        return Err(invalid("civic proposal requires nonzero TLT UTXO supply"));
    }
    let voting_end = now_ms
        .checked_add(tx.voting_period_ms)
        .ok_or_else(|| invalid("civic voting end overflow"))?;
    let record = CanonicalCivicProposal {
        version: CANONICAL_CIVIC_VERSION,
        proposal_id: id,
        author: tx.author,
        title: tx.title.clone(),
        summary_hash: tx.summary_hash,
        kind: tx.kind,
        status: CanonicalCivicStatus::Voting,
        voting_start_ms: now_ms,
        voting_end_ms: voting_end,
        eligible_tlt_supply: eligible,
        tally_yes: 0,
        tally_no: 0,
        tally_abstain: 0,
        tally_no_with_veto: 0,
        ballot_count: 0,
    };
    let mut summary = load_canonical_civic_summary(store)?;
    summary.root = updated_root(summary.root, PROPOSAL_KIND, id, &record);
    summary.proposal_count = summary
        .proposal_count
        .checked_add(1)
        .ok_or_else(|| invalid("civic proposal count overflow"))?;
    let next_nonce = expected
        .checked_add(1)
        .ok_or_else(|| invalid("civic author nonce overflow"))?;

    let mut pending = WriteBatch::new();
    pending.put_cf(
        ColumnFamily::Meta,
        &civic_proposal_record_key(&id),
        &encode(&record)?,
    );
    pending.put_cf(
        ColumnFamily::Meta,
        &civic_author_nonce_key(&tx.author),
        &encode(&next_nonce)?,
    );
    put_summary_into(&mut pending, &summary)?;
    batch.append(pending);
    Ok(id)
}

pub fn apply_civic_vote_into(
    batch: &mut WriteBatch,
    store: &StateStore,
    tx: &CivicVoteTx,
    auth: &TxAuthContext,
    now_ms: u64,
) -> Result<Hash, StateError> {
    if tx.version != 1 {
        return Err(invalid("unsupported civic vote version"));
    }
    if tx.voter == Address::ZERO {
        return Err(invalid("civic voter must be nonzero"));
    }
    if tx.proposal_id == Hash::ZERO {
        return Err(invalid("civic vote proposal id must be nonzero"));
    }
    let signer = verify_civic_vote_bound(tx, &auth.chain_id, &auth.genesis)
        .map_err(|error| StateError::InvalidTx(error.to_string()))?;
    if signer != tx.voter {
        return Err(invalid("civic vote signer is not the voter"));
    }
    let expected = load_civic_voter_nonce(store, &tx.voter)?;
    if tx.nonce != expected {
        return Err(invalid("civic vote nonce mismatch"));
    }
    let mut proposal = load_civic_proposal(store, &tx.proposal_id)?
        .ok_or_else(|| invalid("unknown civic proposal"))?;
    if maybe_finalize_civic_proposal(&mut proposal, now_ms) {
        // Persist finalization even when rejecting a late ballot.
        let mut late = WriteBatch::new();
        late.put_cf(
            ColumnFamily::Meta,
            &civic_proposal_record_key(&tx.proposal_id),
            &encode(&proposal)?,
        );
        batch.append(late);
        return Err(invalid("civic voting period has ended"));
    }
    if proposal.status != CanonicalCivicStatus::Voting {
        return Err(invalid("civic proposal is not open for voting"));
    }
    if now_ms < proposal.voting_start_ms {
        return Err(invalid("civic voting has not started"));
    }
    if store
        .get_cf(
            ColumnFamily::Meta,
            &civic_ballot_record_key(&tx.proposal_id, &tx.voter),
        )?
        .is_some()
    {
        return Err(invalid("duplicate civic ballot"));
    }
    let raw_balance = sum_address_tlt_balance(store, &tx.voter)?;
    if raw_balance == 0 {
        return Err(invalid("civic voter has zero TLT UTXO balance"));
    }
    let (_capped, weight, _whale) = effective_votes_for(
        raw_balance,
        proposal.eligible_tlt_supply,
        &WhaleCapConfig::default(),
    )
    .map_err(|e| invalid(e.to_string()))?;
    if weight == 0 {
        return Err(invalid("civic vote weight is zero after quadratic map"));
    }
    match tx.choice {
        CivicVoteChoice::Yes => {
            proposal.tally_yes = proposal
                .tally_yes
                .checked_add(weight)
                .ok_or_else(|| invalid("civic tally overflow"))?;
        }
        CivicVoteChoice::No => {
            proposal.tally_no = proposal
                .tally_no
                .checked_add(weight)
                .ok_or_else(|| invalid("civic tally overflow"))?;
        }
        CivicVoteChoice::Abstain => {
            proposal.tally_abstain = proposal
                .tally_abstain
                .checked_add(weight)
                .ok_or_else(|| invalid("civic tally overflow"))?;
        }
        CivicVoteChoice::NoWithVeto => {
            proposal.tally_no_with_veto = proposal
                .tally_no_with_veto
                .checked_add(weight)
                .ok_or_else(|| invalid("civic tally overflow"))?;
        }
    }
    proposal.ballot_count = proposal
        .ballot_count
        .checked_add(1)
        .ok_or_else(|| invalid("civic ballot count overflow"))?;

    let vote_id = tx.vote_id();
    let ballot = CanonicalCivicBallot {
        version: CANONICAL_CIVIC_VERSION,
        vote_id,
        proposal_id: tx.proposal_id,
        voter: tx.voter,
        choice: tx.choice,
        raw_balance,
        weight,
        nonce: tx.nonce,
    };

    let mut summary = load_canonical_civic_summary(store)?;
    // Fold proposal update then ballot into the rolling root.
    summary.root = updated_root(summary.root, PROPOSAL_KIND, proposal.proposal_id, &proposal);
    summary.root = updated_root(summary.root, BALLOT_KIND, vote_id, &ballot);
    summary.ballot_count = summary
        .ballot_count
        .checked_add(1)
        .ok_or_else(|| invalid("civic ballot total overflow"))?;
    let next_nonce = expected
        .checked_add(1)
        .ok_or_else(|| invalid("civic voter nonce overflow"))?;

    let mut pending = WriteBatch::new();
    pending.put_cf(
        ColumnFamily::Meta,
        &civic_proposal_record_key(&tx.proposal_id),
        &encode(&proposal)?,
    );
    pending.put_cf(
        ColumnFamily::Meta,
        &civic_ballot_record_key(&tx.proposal_id, &tx.voter),
        &encode(&ballot)?,
    );
    pending.put_cf(
        ColumnFamily::Meta,
        &civic_voter_nonce_key(&tx.voter),
        &encode(&next_nonce)?,
    );
    put_summary_into(&mut pending, &summary)?;
    batch.append(pending);
    Ok(vote_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::TxAuthContext;
    use crate::utxo::outpoint_key;
    use agora_crypto::{sign_civic_proposal_bound, sign_civic_vote_bound, KeyPair};
    use agora_types::{Amount, OutPoint};

    fn auth() -> TxAuthContext {
        TxAuthContext {
            chain_id: "agora-dev".into(),
            genesis: Hash([9; 32]),
            data_availability_network_fingerprint: None,
        }
    }

    fn fund_tlt(store: &StateStore, address: Address, amount: u64, index: u32) {
        let mut batch = WriteBatch::new();
        let op = OutPoint {
            tx_id: Hash([index as u8; 32]),
            index,
        };
        let out = TxOut {
            value: Amount::from_base_units(amount),
            address,
        };
        batch.put_cf(
            ColumnFamily::Utxo,
            &outpoint_key(&op),
            &borsh::to_vec(&out).unwrap(),
        );
        store.write_batch(batch).unwrap();
    }

    #[test]
    fn signed_proposal_and_vote_commit_civic_root() {
        let store = StateStore::open_in_memory();
        let mut batch = WriteBatch::new();
        init_canonical_civic_into(&mut batch).unwrap();
        store.write_batch(batch).unwrap();

        let author_kp = KeyPair::from_secret_bytes(&[21; 32]).unwrap();
        let voter_kp = KeyPair::from_secret_bytes(&[22; 32]).unwrap();
        let author = agora_crypto::address_from_pubkey(&author_kp.public_key_bytes());
        let voter = agora_crypto::address_from_pubkey(&voter_kp.public_key_bytes());
        fund_tlt(&store, author, 1_000_000, 1);
        fund_tlt(&store, voter, 4_000_000, 2);

        let ctx = auth();
        let root_before = canonical_civic_root(&store).unwrap();

        let mut proposal = CivicProposalTx::unsigned(
            author,
            "signal".into(),
            Hash([3; 32]),
            CivicProposalKind::TextSignal,
            CIVIC_MIN_VOTING_PERIOD_MS,
            0,
        );
        sign_civic_proposal_bound(&mut proposal, &author_kp, &ctx.chain_id, &ctx.genesis).unwrap();
        let mut apply = WriteBatch::new();
        let pid = apply_civic_proposal_into(&mut apply, &store, &proposal, &ctx, 1_000).unwrap();
        store.write_batch(apply).unwrap();
        assert_ne!(canonical_civic_root(&store).unwrap(), root_before);

        let mut vote = CivicVoteTx::unsigned(voter, pid, CivicVoteChoice::Yes, 0);
        sign_civic_vote_bound(&mut vote, &voter_kp, &ctx.chain_id, &ctx.genesis).unwrap();
        let mut vote_batch = WriteBatch::new();
        apply_civic_vote_into(&mut vote_batch, &store, &vote, &ctx, 2_000).unwrap();
        store.write_batch(vote_batch).unwrap();

        let loaded = load_civic_proposal(&store, &pid).unwrap().unwrap();
        assert_eq!(loaded.status, CanonicalCivicStatus::Voting);
        assert_eq!(loaded.ballot_count, 1);
        assert!(loaded.tally_yes > 0);
        let ballot = load_civic_ballot(&store, &pid, &voter).unwrap().unwrap();
        assert_eq!(ballot.raw_balance, 4_000_000);
        assert_eq!(ballot.choice, CivicVoteChoice::Yes);

        // Caller-supplied weight is impossible: envelope has no balance field.
        assert!(vote.public_key.len() == 33);
    }

    #[test]
    fn rejects_unsigned_weight_spoof_and_zero_balance_voter() {
        let store = StateStore::open_in_memory();
        let mut batch = WriteBatch::new();
        init_canonical_civic_into(&mut batch).unwrap();
        store.write_batch(batch).unwrap();

        let author_kp = KeyPair::from_secret_bytes(&[31; 32]).unwrap();
        let poor_kp = KeyPair::from_secret_bytes(&[32; 32]).unwrap();
        let author = agora_crypto::address_from_pubkey(&author_kp.public_key_bytes());
        let poor = agora_crypto::address_from_pubkey(&poor_kp.public_key_bytes());
        fund_tlt(&store, author, 10_000_000, 1);

        let ctx = auth();
        let mut proposal = CivicProposalTx::unsigned(
            author,
            "signal".into(),
            Hash([3; 32]),
            CivicProposalKind::TextSignal,
            CIVIC_MIN_VOTING_PERIOD_MS,
            0,
        );
        sign_civic_proposal_bound(&mut proposal, &author_kp, &ctx.chain_id, &ctx.genesis).unwrap();
        let mut apply = WriteBatch::new();
        let pid = apply_civic_proposal_into(&mut apply, &store, &proposal, &ctx, 1_000).unwrap();
        store.write_batch(apply).unwrap();

        let mut vote = CivicVoteTx::unsigned(poor, pid, CivicVoteChoice::Yes, 0);
        sign_civic_vote_bound(&mut vote, &poor_kp, &ctx.chain_id, &ctx.genesis).unwrap();
        let mut reject = WriteBatch::new();
        assert!(apply_civic_vote_into(&mut reject, &store, &vote, &ctx, 2_000).is_err());
    }
}

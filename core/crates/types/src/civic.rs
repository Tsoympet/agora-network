//! Honest on-chain civic proposal and Ecclesia ballot envelopes.
//!
//! These are secp256k1-bound consensus types. They replace the unsigned
//! local-admin `CivicSnapshot` path for binding votes. Vote weight is **not**
//! carried in the envelope — the state machine derives TLT UTXO balance at
//! apply time (quadratic after the 5% whale cap).

use borsh::{BorshDeserialize, BorshSerialize};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::{Address, Hash};

/// Domain separator for network-bound civic proposal submissions.
pub const CIVIC_PROPOSAL_DOMAIN: &[u8] = b"agora-civic-proposal-v1";
/// Domain separator for network-bound civic ballots.
pub const CIVIC_VOTE_DOMAIN: &[u8] = b"agora-civic-vote-v1";

/// Maximum UTF-8 bytes accepted for an on-chain proposal title.
pub const CIVIC_PROPOSAL_TITLE_MAX_BYTES: usize = 128;
/// Minimum voting period (1 hour).
pub const CIVIC_MIN_VOTING_PERIOD_MS: u64 = 3_600_000;
/// Maximum voting period (30 days).
pub const CIVIC_MAX_VOTING_PERIOD_MS: u64 = 2_592_000_000;

/// On-chain proposal class for the honest civic lane (v1 = TextSignal only).
#[derive(
    Clone, Copy, PartialEq, Eq, Debug, BorshSerialize, BorshDeserialize, Serialize, Deserialize, TS,
)]
#[ts(export)]
pub enum CivicProposalKind {
    /// Soft Ecclesia signal — no protocol side effect on pass.
    TextSignal,
}

/// Ballot choice (Cosmos-style, including NoWithVeto).
#[derive(
    Clone, Copy, PartialEq, Eq, Debug, Hash, BorshSerialize, BorshDeserialize, Serialize, Deserialize, TS,
)]
#[ts(export)]
pub enum CivicVoteChoice {
    Yes,
    No,
    Abstain,
    NoWithVeto,
}

/// Author-signed civic proposal. Opens voting immediately on apply.
#[derive(
    Clone, PartialEq, Eq, Debug, BorshSerialize, BorshDeserialize, Serialize, Deserialize, TS,
)]
#[ts(export)]
pub struct CivicProposalTx {
    pub version: u32,
    pub author: Address,
    pub title: String,
    pub summary_hash: Hash,
    pub kind: CivicProposalKind,
    /// Voting window length from the including block's `timestamp_ms`.
    pub voting_period_ms: u64,
    pub nonce: u64,
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
}

impl CivicProposalTx {
    pub fn unsigned(
        author: Address,
        title: String,
        summary_hash: Hash,
        kind: CivicProposalKind,
        voting_period_ms: u64,
        nonce: u64,
    ) -> Self {
        Self {
            version: 1,
            author,
            title,
            summary_hash,
            kind,
            voting_period_ms,
            nonce,
            public_key: Vec::new(),
            signature: Vec::new(),
        }
    }

    pub fn signing_bytes_bound(&self, chain_id: &str, genesis: &Hash) -> Vec<u8> {
        let body = (
            CIVIC_PROPOSAL_DOMAIN,
            chain_id,
            genesis.as_bytes(),
            self.version,
            self.author,
            &self.title,
            self.summary_hash,
            self.kind,
            self.voting_period_ms,
            self.nonce,
        );
        borsh::to_vec(&body).expect("borsh serialize civic proposal body")
    }

    pub fn proposal_id(&self) -> Hash {
        Hash::hash_borsh(self)
    }
}

/// Voter-signed Ecclesia ballot. Weight is derived from live TLT UTXOs.
#[derive(
    Clone, PartialEq, Eq, Debug, BorshSerialize, BorshDeserialize, Serialize, Deserialize, TS,
)]
#[ts(export)]
pub struct CivicVoteTx {
    pub version: u32,
    pub voter: Address,
    pub proposal_id: Hash,
    pub choice: CivicVoteChoice,
    pub nonce: u64,
    pub public_key: Vec<u8>,
    pub signature: Vec<u8>,
}

impl CivicVoteTx {
    pub fn unsigned(
        voter: Address,
        proposal_id: Hash,
        choice: CivicVoteChoice,
        nonce: u64,
    ) -> Self {
        Self {
            version: 1,
            voter,
            proposal_id,
            choice,
            nonce,
            public_key: Vec::new(),
            signature: Vec::new(),
        }
    }

    pub fn signing_bytes_bound(&self, chain_id: &str, genesis: &Hash) -> Vec<u8> {
        let body = (
            CIVIC_VOTE_DOMAIN,
            chain_id,
            genesis.as_bytes(),
            self.version,
            self.voter,
            self.proposal_id,
            self.choice,
            self.nonce,
        );
        borsh::to_vec(&body).expect("borsh serialize civic vote body")
    }

    pub fn vote_id(&self) -> Hash {
        Hash::hash_borsh(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civic_envelopes_roundtrip_and_bind_chain() {
        let mut proposal = CivicProposalTx::unsigned(
            Address([1; 20]),
            "signal".into(),
            Hash([2; 32]),
            CivicProposalKind::TextSignal,
            CIVIC_MIN_VOTING_PERIOD_MS,
            0,
        );
        let bytes = borsh::to_vec(&proposal).unwrap();
        assert_eq!(
            CivicProposalTx::try_from_slice(&bytes).unwrap(),
            proposal
        );
        let unsigned_id = proposal.proposal_id();
        proposal.signature = vec![9; 64];
        assert_ne!(proposal.proposal_id(), unsigned_id);
        assert_ne!(
            proposal.signing_bytes_bound("agora-dev", &Hash::ZERO),
            proposal.signing_bytes_bound("agora-testnet", &Hash::ZERO)
        );

        let mut vote = CivicVoteTx::unsigned(
            Address([3; 20]),
            Hash([4; 32]),
            CivicVoteChoice::Yes,
            1,
        );
        let vote_bytes = borsh::to_vec(&vote).unwrap();
        assert_eq!(CivicVoteTx::try_from_slice(&vote_bytes).unwrap(), vote);
        let unsigned_vote = vote.vote_id();
        vote.signature = vec![8; 64];
        assert_ne!(vote.vote_id(), unsigned_vote);
    }
}

//! Mempool admission for author-signed civic proposals and voter-signed ballots.

use agora_types::{Address, CivicProposalTx, CivicVoteTx, Hash, CIVIC_PROPOSAL_TITLE_MAX_BYTES};

use crate::P2pError;

use super::Mempool;

impl Mempool {
    pub fn get_civic_proposal(&self, id: &Hash) -> Option<&CivicProposalTx> {
        self.civic_proposals.get(id)
    }

    pub fn get_civic_vote(&self, id: &Hash) -> Option<&CivicVoteTx> {
        self.civic_votes.get(id)
    }

    pub fn admit_civic_proposal(&mut self, tx: CivicProposalTx) -> Result<Hash, P2pError> {
        if tx.version != 1 {
            return Err(P2pError::MempoolRejected(
                "unsupported civic proposal version".into(),
            ));
        }
        if tx.public_key.len() != 33 || tx.signature.len() != 64 {
            return Err(P2pError::MempoolRejected(
                "civic proposal missing secp256k1 auth".into(),
            ));
        }
        if tx.title.is_empty() || tx.title.len() > CIVIC_PROPOSAL_TITLE_MAX_BYTES {
            return Err(P2pError::MempoolRejected(
                "civic proposal title length invalid".into(),
            ));
        }
        let id = tx.proposal_id();
        if self.civic_proposals.contains_key(&id) {
            return Ok(id);
        }
        if self.len() >= self.max_size {
            return Err(P2pError::MempoolRejected("mempool full".into()));
        }
        if self.reserved_civic_authors.contains_key(&tx.author) {
            return Err(P2pError::MempoolRejected(
                "author already has a pending civic proposal nonce".into(),
            ));
        }
        self.reserved_civic_authors.insert(tx.author, id);
        self.civic_proposals.insert(id, tx);
        self.persist_best_effort();
        Ok(id)
    }

    pub fn admit_civic_vote(&mut self, tx: CivicVoteTx) -> Result<Hash, P2pError> {
        if tx.version != 1 {
            return Err(P2pError::MempoolRejected(
                "unsupported civic vote version".into(),
            ));
        }
        if tx.public_key.len() != 33 || tx.signature.len() != 64 {
            return Err(P2pError::MempoolRejected(
                "civic vote missing secp256k1 auth".into(),
            ));
        }
        if tx.proposal_id == Hash::ZERO {
            return Err(P2pError::MempoolRejected(
                "civic vote proposal id must be nonzero".into(),
            ));
        }
        let id = tx.vote_id();
        if self.civic_votes.contains_key(&id) {
            return Ok(id);
        }
        if self.len() >= self.max_size {
            return Err(P2pError::MempoolRejected("mempool full".into()));
        }
        if self.reserved_civic_voters.contains_key(&tx.voter) {
            return Err(P2pError::MempoolRejected(
                "voter already has a pending civic vote nonce".into(),
            ));
        }
        self.reserved_civic_voters.insert(tx.voter, id);
        self.civic_votes.insert(id, tx);
        self.persist_best_effort();
        Ok(id)
    }

    pub fn select_civic_proposals(&self, max: usize) -> Vec<CivicProposalTx> {
        let mut entries: Vec<_> = self.civic_proposals.values().cloned().collect();
        entries.sort_by(|a, b| a.proposal_id().as_bytes().cmp(b.proposal_id().as_bytes()));
        if entries.len() > max {
            entries.truncate(max);
        }
        entries
    }

    pub fn select_civic_votes(&self, max: usize) -> Vec<CivicVoteTx> {
        let mut entries: Vec<_> = self.civic_votes.values().cloned().collect();
        entries.sort_by(|a, b| a.vote_id().as_bytes().cmp(b.vote_id().as_bytes()));
        if entries.len() > max {
            entries.truncate(max);
        }
        entries
    }

    pub(super) fn evict_civic_from_block(&mut self, block: &agora_types::Block) {
        let mut spent_authors = std::collections::HashSet::<Address>::new();
        for tx in &block.civic_proposals {
            self.civic_proposals.remove(&tx.proposal_id());
            spent_authors.insert(tx.author);
        }
        self.reserved_civic_authors
            .retain(|author, _| !spent_authors.contains(author));

        let mut spent_voters = std::collections::HashSet::<Address>::new();
        for tx in &block.civic_votes {
            self.civic_votes.remove(&tx.vote_id());
            spent_voters.insert(tx.voter);
        }
        self.reserved_civic_voters
            .retain(|voter, _| !spent_voters.contains(voter));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agora_types::{
        Address, CivicProposalKind, CivicVoteChoice, Hash, CIVIC_MIN_VOTING_PERIOD_MS,
    };

    fn proposal(nonce: u64) -> CivicProposalTx {
        let mut tx = CivicProposalTx::unsigned(
            Address([1; 20]),
            "signal".into(),
            Hash([2; 32]),
            CivicProposalKind::TextSignal,
            CIVIC_MIN_VOTING_PERIOD_MS,
            nonce,
        );
        tx.public_key = vec![1; 33];
        tx.signature = vec![2; 64];
        tx
    }

    fn vote(nonce: u64) -> CivicVoteTx {
        let mut tx = CivicVoteTx::unsigned(
            Address([3; 20]),
            Hash([4; 32]),
            CivicVoteChoice::Yes,
            nonce,
        );
        tx.public_key = vec![1; 33];
        tx.signature = vec![2; 64];
        tx
    }

    #[test]
    fn admits_and_evicts_civic_lanes() {
        let mut pool = Mempool::new(8);
        let first = proposal(0);
        let pid = pool.admit_civic_proposal(first.clone()).unwrap();
        assert!(pool.get_civic_proposal(&pid).is_some());
        assert!(pool.admit_civic_proposal(proposal(1)).is_err());

        let first_vote = vote(0);
        let vid = pool.admit_civic_vote(first_vote.clone()).unwrap();
        assert!(pool.get_civic_vote(&vid).is_some());
        assert!(pool.admit_civic_vote(vote(1)).is_err());

        let mut block = agora_types::Block::utxo(
            agora_types::BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 1,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![],
        );
        block.civic_proposals.push(first);
        block.civic_votes.push(first_vote);
        pool.evict_civic_from_block(&block);
        assert!(pool.get_civic_proposal(&pid).is_none());
        assert!(pool.get_civic_vote(&vid).is_none());
        assert!(pool.admit_civic_proposal(proposal(1)).is_ok());
        assert!(pool.admit_civic_vote(vote(1)).is_ok());
    }
}

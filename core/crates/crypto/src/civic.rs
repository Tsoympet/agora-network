//! Sign and verify network-bound civic proposal and ballot envelopes.

use agora_types::{Address, CivicProposalTx, CivicVoteTx, Hash};

use crate::address::address_from_pubkey;
use crate::{CryptoError, KeyPair, PublicKeyBytes, SignatureBytes};

pub fn sign_civic_proposal_bound(
    proposal: &mut CivicProposalTx,
    keypair: &KeyPair,
    chain_id: &str,
    genesis: &Hash,
) -> Result<(), CryptoError> {
    let signature = keypair.sign(&proposal.signing_bytes_bound(chain_id, genesis))?;
    proposal.public_key = keypair.public_key_bytes().to_vec();
    proposal.signature = signature.to_vec();
    Ok(())
}

pub fn verify_civic_proposal_bound(
    proposal: &CivicProposalTx,
    chain_id: &str,
    genesis: &Hash,
) -> Result<Address, CryptoError> {
    if proposal.public_key.len() != 33 || proposal.signature.len() != 64 {
        return Err(CryptoError::InvalidTransactionAuth);
    }
    let mut public_key: PublicKeyBytes = [0; 33];
    public_key.copy_from_slice(&proposal.public_key);
    let mut signature: SignatureBytes = [0; 64];
    signature.copy_from_slice(&proposal.signature);
    KeyPair::verify(
        &public_key,
        &proposal.signing_bytes_bound(chain_id, genesis),
        &signature,
    )?;
    Ok(address_from_pubkey(&public_key))
}

pub fn sign_civic_vote_bound(
    vote: &mut CivicVoteTx,
    keypair: &KeyPair,
    chain_id: &str,
    genesis: &Hash,
) -> Result<(), CryptoError> {
    let signature = keypair.sign(&vote.signing_bytes_bound(chain_id, genesis))?;
    vote.public_key = keypair.public_key_bytes().to_vec();
    vote.signature = signature.to_vec();
    Ok(())
}

pub fn verify_civic_vote_bound(
    vote: &CivicVoteTx,
    chain_id: &str,
    genesis: &Hash,
) -> Result<Address, CryptoError> {
    if vote.public_key.len() != 33 || vote.signature.len() != 64 {
        return Err(CryptoError::InvalidTransactionAuth);
    }
    let mut public_key: PublicKeyBytes = [0; 33];
    public_key.copy_from_slice(&vote.public_key);
    let mut signature: SignatureBytes = [0; 64];
    signature.copy_from_slice(&vote.signature);
    KeyPair::verify(
        &public_key,
        &vote.signing_bytes_bound(chain_id, genesis),
        &signature,
    )?;
    Ok(address_from_pubkey(&public_key))
}

#[cfg(test)]
mod tests {
    use agora_types::{
        Address, CivicProposalKind, CivicVoteChoice, Hash, CIVIC_MIN_VOTING_PERIOD_MS,
    };

    use super::*;

    #[test]
    fn civic_signatures_reject_cross_chain_and_field_edits() {
        let keypair = KeyPair::from_secret_bytes(&[11; 32]).unwrap();
        let genesis = Hash([7; 32]);
        let author = address_from_pubkey(&keypair.public_key_bytes());

        let mut proposal = CivicProposalTx::unsigned(
            author,
            "title".into(),
            Hash([2; 32]),
            CivicProposalKind::TextSignal,
            CIVIC_MIN_VOTING_PERIOD_MS,
            0,
        );
        sign_civic_proposal_bound(&mut proposal, &keypair, "agora-dev", &genesis).unwrap();
        verify_civic_proposal_bound(&proposal, "agora-dev", &genesis).unwrap();
        assert!(verify_civic_proposal_bound(&proposal, "agora-testnet", &genesis).is_err());
        let mut changed = proposal.clone();
        changed.title = "other".into();
        assert!(verify_civic_proposal_bound(&changed, "agora-dev", &genesis).is_err());

        let mut vote =
            CivicVoteTx::unsigned(author, proposal.proposal_id(), CivicVoteChoice::Yes, 0);
        sign_civic_vote_bound(&mut vote, &keypair, "agora-dev", &genesis).unwrap();
        verify_civic_vote_bound(&vote, "agora-dev", &genesis).unwrap();
        assert!(verify_civic_vote_bound(&vote, "agora-testnet", &genesis).is_err());
        let mut vote_changed = vote.clone();
        vote_changed.choice = CivicVoteChoice::No;
        assert!(verify_civic_vote_bound(&vote_changed, "agora-dev", &genesis).is_err());
        let _ = Address::ZERO;
    }
}

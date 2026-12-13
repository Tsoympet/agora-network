use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use agora_governance::{
    civic_overview_json, list_proposals_json, list_topics_json, office_json, proposal_json,
    CivicSnapshot, ProposalKind, TopicCategory, VoteChoice,
};
use agora_types::{
    prove_tlt_tx_merkle, tlt_tx_merkle_root, AccountTransfer, Address, Amount, Block, BlockHeader,
    DataCommitmentAuthorization, DataCommitmentSource, DrcAcceptedOperationReceipt,
    DrcAccountPolicy, DrcAccountPolicyTx, DrcCheckCancelTx, DrcCheckCashTx, DrcCheckCreateTx,
    DrcDepositPreauthTx, DrcEscrowCancelTx, DrcEscrowCreateTx, DrcEscrowFinishTx,
    DrcIssuedTransferTx, DrcLedgerObjectDescriptor, DrcLedgerObjectKind, DrcLedgerObjectPage,
    DrcPaymentChannelClaimTx, DrcPaymentChannelCloseTx, DrcPaymentChannelCreateTx,
    DrcPaymentChannelFundTx, DrcPaymentReceipt, DrcPaymentTx, DrcRegularKeyTx, DrcSignerListTx,
    DrcTicketCreateTx, DrcTrustLineSetTx, Hash, OutPoint, OvlExecutionTx, TltCovenantTx,
    Transaction, TxOut,
};
use serde_json::{json, Value};

use crate::error::RpcError;

/// Spendable UTXO returned by `agora_getUtxos`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UtxoEntry {
    pub outpoint: OutPoint,
    pub value: Amount,
}

/// Native three-asset snapshot for `agora_getAccountBalances`.
///
/// `tlt` is the live UTXO sum. `ovl` / `drc` are account-module balances and
/// shared nonces; a missing account reads as zeros. This is not EVM wei and
/// does not change `agora_getBalance`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountBalances {
    pub tlt: u64,
    pub ovl: u64,
    pub ovl_nonce: u64,
    pub drc: u64,
    pub drc_nonce: u64,
}

/// Mempool / confirmed / missing status for `agora_getTransaction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    Pending,
    Confirmed,
    /// Indexed in a block that is red / non-accepted in the current virtual view.
    Orphaned,
    Unknown,
}

impl TxStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Orphaned => "orphaned",
            Self::Unknown => "unknown",
        }
    }
}

/// Pairwise TLT inclusion proof served with a block-indexed `agora_getTransaction`.
///
/// `tx_merkle_root` is always [`tlt_tx_merkle_root`] over the block's UTXO ids.
/// `header_tx_root` is the committed header field; it equals the Merkle root only
/// for UTXO-only bodies. Light clients verify the siblings against
/// `tx_merkle_root` and treat `header_binds_tx_merkle` as the UTXO-only bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TltInclusionProof {
    pub index: u32,
    pub tx_id: Hash,
    pub siblings: Vec<Hash>,
    pub tx_merkle_root: Hash,
    pub header_tx_root: Hash,
    pub header_binds_tx_merkle: bool,
}

/// Build the inclusion proof for `transactions[index]` when that leaf exists.
pub fn tlt_inclusion_from_block(block: &Block, index: usize) -> Option<TltInclusionProof> {
    let ids: Vec<Hash> = block.transactions.iter().map(Transaction::tx_id).collect();
    let proof = prove_tlt_tx_merkle(&ids, index)?;
    let tx_merkle_root = tlt_tx_merkle_root(&ids);
    Some(TltInclusionProof {
        index: proof.index,
        tx_id: proof.tx_id,
        siblings: proof.siblings,
        tx_merkle_root,
        header_tx_root: block.header.tx_root,
        header_binds_tx_merkle: block.header.tx_root == tx_merkle_root,
    })
}

/// Result of looking up a transaction by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxLookup {
    pub tx_id: Hash,
    pub status: TxStatus,
    pub block_id: Option<Hash>,
    pub index: Option<u32>,
    pub fee: Option<u64>,
    /// Blue-score depth vs best tip (`tip − block + 1`) when confirmed; else `None`.
    pub confirmations: Option<u64>,
    /// Explicit acceptance status (`Accepted` / `ConflictLost` / …). Never infer from color alone.
    pub acceptance: Option<String>,
    pub transaction: Option<Transaction>,
    /// Present when the tx is indexed in a stored block (confirmed or orphaned).
    pub merkle_proof: Option<TltInclusionProof>,
}

/// Mempool / confirmed / missing status for `agora_getTltCovenant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TltCovenantLookup {
    pub tx_id: Hash,
    pub status: TxStatus,
    pub block_id: Option<Hash>,
    pub index: Option<u32>,
    pub fee: Option<u64>,
    pub confirmations: Option<u64>,
    pub transaction: Option<TltCovenantTx>,
}

impl TltCovenantLookup {
    pub fn unknown(tx_id: Hash) -> Self {
        Self {
            tx_id,
            status: TxStatus::Unknown,
            block_id: None,
            index: None,
            fee: None,
            confirmations: None,
            transaction: None,
        }
    }

    pub fn pending(tx: TltCovenantTx, fee: Option<u64>) -> Self {
        Self {
            tx_id: tx.tx_id(),
            status: TxStatus::Pending,
            block_id: None,
            index: None,
            fee,
            confirmations: None,
            transaction: Some(tx),
        }
    }

    pub fn confirmed(tx: TltCovenantTx, block_id: Hash, index: u32, confirmations: u64) -> Self {
        Self {
            tx_id: tx.tx_id(),
            status: TxStatus::Confirmed,
            block_id: Some(block_id),
            index: Some(index),
            fee: None,
            confirmations: Some(confirmations.max(1)),
            transaction: Some(tx),
        }
    }

    pub fn orphaned(tx: TltCovenantTx, block_id: Hash, index: u32) -> Self {
        Self {
            tx_id: tx.tx_id(),
            status: TxStatus::Orphaned,
            block_id: Some(block_id),
            index: Some(index),
            fee: None,
            confirmations: None,
            transaction: Some(tx),
        }
    }
}

/// Mempool / accepted / missing status for `agora_getDataCommitment`.
///
/// `finalized` is only true under the full TLT PoW ∧ ≥⅔ OVL ∧ ≥⅔ DRC predicate.
/// Lab `recordDa` never maps onto these states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataCommitmentLookup {
    pub authorization_id: Hash,
    pub status: String,
    pub block_id: Option<Hash>,
    pub index: Option<u32>,
    pub confirmations: Option<u64>,
    pub finalized: bool,
    pub pow_work_met: bool,
    pub acceptance: Option<String>,
    pub lane_enabled: bool,
    pub authorization: Option<DataCommitmentAuthorization>,
}

impl DataCommitmentLookup {
    pub fn unknown(authorization_id: Hash, lane_enabled: bool) -> Self {
        Self {
            authorization_id,
            status: "unknown".into(),
            block_id: None,
            index: None,
            confirmations: None,
            finalized: false,
            pow_work_met: false,
            acceptance: None,
            lane_enabled,
            authorization: None,
        }
    }

    pub fn pending(authorization: DataCommitmentAuthorization, lane_enabled: bool) -> Self {
        Self {
            authorization_id: authorization.authorization_id(),
            status: "pending".into(),
            block_id: None,
            index: None,
            confirmations: None,
            finalized: false,
            pow_work_met: false,
            acceptance: None,
            lane_enabled,
            authorization: Some(authorization),
        }
    }
}

/// One pending mempool entry for `agora_getMempool`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MempoolEntry {
    pub tx_id: Hash,
    pub fee: Option<u64>,
    pub transaction: Transaction,
}

/// Operator-facing node snapshot for `agora_getNodeInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeInfo {
    pub network: String,
    pub version: String,
    pub peer_id: Option<String>,
    pub connected_peers: Option<u32>,
    pub tip_count: usize,
    pub mempool_count: usize,
    pub pow_algorithm: String,
    pub bits: u32,
    pub archival: bool,
    pub hot_window: u32,
    pub allow_fund: bool,
    /// Bech32m miner payout address when known.
    pub miner_address: Option<String>,
    /// Hex id of Block 0 for this datadir / network.
    ///
    /// This is the gossip / IBD / mining `BlockHeader` hash (`Block::id`).
    /// It is not the Trident header commitment hash.
    pub genesis_hash: Option<String>,
    /// Signing domain chain id (`agora-mainnet-1` / `agora-testnet-1` / `agora-dev`).
    pub chain_id: Option<String>,
    /// Minimum mempool relay fee (`in − out`) in base units.
    pub min_relay_fee: u64,
    /// SHA-256 of the live `TridentHeader` envelope when this datadir is Trident.
    /// Absent on frozen v2. Never used as a gossip parent or mining identity.
    pub trident_header_hash: Option<String>,
    /// Artifact identity committed into the Trident network fingerprint.
    pub artifact_identity: Option<String>,
    /// Manifest Block 0 commitment hash (offline `BlockZeroState` domain).
    pub block_zero_commitment: Option<String>,
}

/// Fee guidance for wallets (`agora_estimateFee`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeeEstimate {
    pub min_relay_fee: u64,
    /// Suggested fee for a typical single-input transfer.
    /// Live nodes use mempool median + congestion premium (Bitcoin-class fee market).
    pub suggested_fee: u64,
}

/// Effective canonical DepositAuth status for one recipient/source pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrcDepositPreauthStatus {
    pub preauthorized: bool,
    pub deposit_auth_required: bool,
    pub deposit_authorized: bool,
}

impl TxLookup {
    pub fn unknown(tx_id: Hash) -> Self {
        Self {
            tx_id,
            status: TxStatus::Unknown,
            block_id: None,
            index: None,
            fee: None,
            confirmations: None,
            acceptance: None,
            transaction: None,
            merkle_proof: None,
        }
    }

    pub fn pending(tx: Transaction, fee: Option<u64>) -> Self {
        Self {
            tx_id: tx.tx_id(),
            status: TxStatus::Pending,
            block_id: None,
            index: None,
            fee,
            confirmations: None,
            acceptance: None,
            transaction: Some(tx),
            merkle_proof: None,
        }
    }

    pub fn confirmed(tx: Transaction, block_id: Hash, index: u32, confirmations: u64) -> Self {
        Self {
            tx_id: tx.tx_id(),
            status: TxStatus::Confirmed,
            block_id: Some(block_id),
            index: Some(index),
            fee: None,
            confirmations: Some(confirmations.max(1)),
            acceptance: Some("Accepted".into()),
            transaction: Some(tx),
            merkle_proof: None,
        }
    }

    pub fn orphaned(tx: Transaction, block_id: Hash, index: u32) -> Self {
        Self {
            tx_id: tx.tx_id(),
            status: TxStatus::Orphaned,
            block_id: Some(block_id),
            index: Some(index),
            fee: None,
            confirmations: None,
            acceptance: None,
            transaction: Some(tx),
            merkle_proof: None,
        }
    }

    pub fn with_acceptance(mut self, acceptance: impl Into<String>) -> Self {
        self.acceptance = Some(acceptance.into());
        self
    }

    /// Attach the pairwise TLT proof from the storing block. No-op when the
    /// lookup has no index or the leaf is missing (pending / unknown).
    pub fn with_block_merkle(mut self, block: &Block) -> Self {
        if let Some(index) = self.index {
            self.merkle_proof = tlt_inclusion_from_block(block, index as usize);
        }
        self
    }
}

/// Node-facing surface the RPC dispatcher calls into.
pub trait RpcBackend: Send {
    fn dag_tips(&self) -> Vec<Hash>;
    fn get_block(&self, hash: &Hash) -> Option<Block>;
    /// Mempool → confirmed index → unknown (never hard-errors on missing).
    fn get_transaction(&self, tx_id: &Hash) -> Result<TxLookup, RpcError>;
    /// Pending mempool snapshot (fee-desc, then `tx_id`), capped by `limit`.
    fn get_mempool(&self, limit: usize) -> Result<Vec<MempoolEntry>, RpcError>;
    /// Local node / storage / tip snapshot for explorers and operators.
    fn get_node_info(&self) -> Result<NodeInfo, RpcError>;
    /// Minimum / suggested fee for wallet coin selection.
    fn estimate_fee(&self) -> Result<FeeEstimate, RpcError>;
    fn submit_transaction(&mut self, tx: Transaction) -> Result<Hash, RpcError>;
    fn submit_tlt_covenant(&mut self, tx: TltCovenantTx) -> Result<Hash, RpcError>;
    fn get_tlt_covenant(&self, tx_id: &Hash) -> Result<TltCovenantLookup, RpcError>;
    fn submit_data_commitment(
        &mut self,
        authorization: DataCommitmentAuthorization,
    ) -> Result<Hash, RpcError>;
    fn get_data_commitment(
        &self,
        authorization_id: Option<&Hash>,
        source: Option<DataCommitmentSource>,
        sequence: Option<u64>,
    ) -> Result<DataCommitmentLookup, RpcError>;
    fn submit_account_transfer(&mut self, tx: AccountTransfer) -> Result<Hash, RpcError>;
    fn submit_ovl_execution(&mut self, tx: OvlExecutionTx) -> Result<Hash, RpcError>;
    /// Ethereum JSON-RPC over the canonical OVL execution world.
    ///
    /// The default is method-not-found so backends that have not loaded an
    /// execution world cannot invent balances or receipts.
    fn ovl_ethereum_rpc(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let _ = params;
        Err(RpcError::MethodNotFound(method.to_string()))
    }
    fn submit_drc_payment(&mut self, tx: DrcPaymentTx) -> Result<Hash, RpcError>;
    fn submit_drc_account_policy(&mut self, tx: DrcAccountPolicyTx) -> Result<Hash, RpcError>;
    fn submit_drc_deposit_preauth(&mut self, tx: DrcDepositPreauthTx) -> Result<Hash, RpcError>;
    fn submit_drc_regular_key(&mut self, tx: DrcRegularKeyTx) -> Result<Hash, RpcError>;
    fn submit_drc_signer_list(&mut self, tx: DrcSignerListTx) -> Result<Hash, RpcError>;
    fn submit_drc_ticket_create(&mut self, tx: DrcTicketCreateTx) -> Result<Hash, RpcError>;
    fn submit_drc_escrow_create(&mut self, tx: DrcEscrowCreateTx) -> Result<Hash, RpcError>;
    fn submit_drc_escrow_finish(&mut self, tx: DrcEscrowFinishTx) -> Result<Hash, RpcError>;
    fn submit_drc_escrow_cancel(&mut self, tx: DrcEscrowCancelTx) -> Result<Hash, RpcError>;
    fn submit_drc_check_create(&mut self, tx: DrcCheckCreateTx) -> Result<Hash, RpcError>;
    fn submit_drc_check_cash(&mut self, tx: DrcCheckCashTx) -> Result<Hash, RpcError>;
    fn submit_drc_check_cancel(&mut self, tx: DrcCheckCancelTx) -> Result<Hash, RpcError>;
    fn get_drc_ticket(&self, owner: &Address, ticket_sequence: u64) -> Result<Value, RpcError>;
    fn get_drc_escrow(&self, escrow_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_escrow_receipt(&self, escrow_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_check(&self, check_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_check_receipt(&self, check_id: &Hash) -> Result<Value, RpcError>;
    fn submit_drc_payment_channel_create(
        &mut self,
        tx: DrcPaymentChannelCreateTx,
    ) -> Result<Hash, RpcError>;
    fn submit_drc_payment_channel_fund(
        &mut self,
        tx: DrcPaymentChannelFundTx,
    ) -> Result<Hash, RpcError>;
    fn submit_drc_payment_channel_claim(
        &mut self,
        tx: DrcPaymentChannelClaimTx,
    ) -> Result<Hash, RpcError>;
    fn submit_drc_payment_channel_close(
        &mut self,
        tx: DrcPaymentChannelCloseTx,
    ) -> Result<Hash, RpcError>;
    fn get_drc_payment_channel(&self, channel_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_payment_channel_receipt(&self, channel_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_payment_channel_fund_event(&self, fund_tx_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_payment_channel_claim_event(&self, claim_tx_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_payment_channel_schedule_event(&self, close_tx_id: &Hash)
        -> Result<Value, RpcError>;
    fn verify_drc_payment_channel_claim(
        &self,
        channel_id: &Hash,
        cumulative_authorized: Amount,
        channel_claim_signature: &[u8],
    ) -> Result<Value, RpcError>;
    fn submit_drc_trust_line_set(&mut self, tx: DrcTrustLineSetTx) -> Result<Hash, RpcError>;
    fn submit_drc_issued_transfer(&mut self, tx: DrcIssuedTransferTx) -> Result<Hash, RpcError>;
    fn get_drc_trust_line(
        &self,
        holder: &Address,
        asset: &agora_types::IssuedAssetId,
    ) -> Result<Value, RpcError>;
    fn get_drc_issuer_liability(
        &self,
        asset: &agora_types::IssuedAssetId,
    ) -> Result<Value, RpcError>;
    fn get_drc_issued_transfer_receipt(&self, transfer_tx_id: &Hash) -> Result<Value, RpcError>;
    fn submit_drc_issued_asset_policy_set(
        &mut self,
        tx: agora_types::DrcIssuedAssetPolicySetTx,
    ) -> Result<Hash, RpcError>;
    fn submit_drc_trust_line_issuer_control(
        &mut self,
        tx: agora_types::DrcTrustLineIssuerControlTx,
    ) -> Result<Hash, RpcError>;
    fn submit_drc_issued_clawback(
        &mut self,
        tx: agora_types::DrcIssuedClawbackTx,
    ) -> Result<Hash, RpcError>;
    fn get_drc_issued_asset_policy(
        &self,
        asset: &agora_types::IssuedAssetId,
    ) -> Result<Value, RpcError>;
    fn get_drc_issued_asset_policy_receipt(
        &self,
        policy_set_tx_id: &Hash,
    ) -> Result<Value, RpcError>;
    fn get_drc_trust_line_issuer_control_receipt(
        &self,
        control_tx_id: &Hash,
    ) -> Result<Value, RpcError>;
    fn get_drc_issued_clawback_receipt(&self, clawback_tx_id: &Hash) -> Result<Value, RpcError>;
    fn submit_drc_offer_create(
        &mut self,
        tx: agora_types::DrcOfferCreateTx,
    ) -> Result<Hash, RpcError>;
    fn submit_drc_offer_cancel(
        &mut self,
        tx: agora_types::DrcOfferCancelTx,
    ) -> Result<Hash, RpcError>;
    fn get_drc_offer(&self, offer_id: &Hash) -> Result<Value, RpcError>;
    fn get_drc_account_offers(
        &self,
        account: &Address,
        cursor: Option<agora_types::DrcOfferCursor>,
        limit: Option<usize>,
    ) -> Result<Value, RpcError>;
    fn get_drc_book_offers(
        &self,
        book: &agora_types::DrcOfferBook,
        cursor: Option<agora_types::DrcOfferBookCursor>,
        limit: Option<usize>,
    ) -> Result<Value, RpcError>;
    fn get_drc_object(
        &self,
        object_id: &Hash,
    ) -> Result<Option<DrcLedgerObjectDescriptor>, RpcError>;
    fn get_drc_account_objects(
        &self,
        owner: &Address,
        kind: Option<DrcLedgerObjectKind>,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<DrcLedgerObjectPage, RpcError>;
    fn get_drc_operation(
        &self,
        operation_id: &Hash,
    ) -> Result<Option<DrcAcceptedOperationReceipt>, RpcError>;
    fn get_drc_transaction(
        &self,
        transaction_id: &Hash,
    ) -> Result<Option<DrcAcceptedOperationReceipt>, RpcError>;
    /// Canonical virtual-view policy + shared DRC nonce; absent means unknown account.
    fn get_drc_account_policy(
        &self,
        account: &Address,
    ) -> Result<Option<(DrcAccountPolicy, u64)>, RpcError>;
    /// Canonical point query only; no address or authorization enumeration.
    fn get_drc_deposit_preauth(
        &self,
        owner: &Address,
        authorized_source: &Address,
    ) -> Result<Option<DrcDepositPreauthStatus>, RpcError>;
    fn get_drc_account_keys(
        &self,
        account: &Address,
    ) -> Result<Option<(Option<Address>, u64)>, RpcError>;
    /// Returns quorum and entry count only (no signer enumeration).
    fn get_drc_account_signer_list(
        &self,
        account: &Address,
    ) -> Result<Option<(u32, u32, u64)>, RpcError>;
    /// Root-committed canonical settlement only; pending is intentionally out of scope.
    fn get_drc_payment(&self, payment_id: &Hash) -> Result<Option<DrcPaymentReceipt>, RpcError>;
    /// Exact recipient/invoice lookup; never scans or reports pending payments.
    fn get_drc_payment_by_invoice(
        &self,
        recipient: &Address,
        invoice_id: &Hash,
    ) -> Result<Option<DrcPaymentReceipt>, RpcError>;
    fn get_balance(&self, address: &Address) -> Amount;
    /// TLT UTXO sum plus native OVL/DRC account balance and nonce.
    fn get_account_balances(&self, address: &Address) -> Result<AccountBalances, RpcError>;
    /// Live UTXO set for wallet coin selection.
    fn get_utxos(&self, address: &Address) -> Result<Vec<UtxoEntry>, RpcError>;
    /// Testnet / faucet credit path. Production node backends may reject this.
    fn fund_address(&mut self, address: Address, amount: Amount) -> Result<Amount, RpcError>;
    /// Mining template (header + coinbase txs) for the CPU sidecar / stratum.
    fn get_block_template(&self) -> Result<Block, RpcError>;
    /// Blue-score–anchored RandomX epoch for a template's parents (default 0).
    fn randomx_epoch(&self, parents: &[Hash]) -> u64 {
        let _ = parents;
        0
    }
    /// Admit a mined block after PoW verification (node) or local insert (tests).
    fn submit_block(&mut self, block: Block) -> Result<Hash, RpcError>;

    // --- Trident finality / staking ---
    fn get_finality(&self, block_hash: &Hash) -> Result<Value, RpcError>;
    fn get_finalized_tip(&self) -> Result<Value, RpcError>;
    fn submit_attestation(&mut self, attestation: Value) -> Result<Value, RpcError>;
    fn get_validator_set(&self, asset: &str, epoch: Option<u64>) -> Result<Value, RpcError>;
    fn get_validator(&self, asset: &str, operator: &Address) -> Result<Value, RpcError>;
    fn get_reward_pool(&self, asset: &str) -> Result<Value, RpcError>;
    fn get_native_asset_supply(&self, asset: &str) -> Result<Value, RpcError>;
    fn get_protocol_treasuries(&self) -> Result<Value, RpcError>;
    fn get_community_registry(&self, limit: usize) -> Result<Value, RpcError>;
    fn submit_passport_attestation(
        &mut self,
        attestation: agora_types::PassportAttestation,
    ) -> Result<Hash, RpcError>;
    fn get_passport_attestation(&self, attestation_id: &Hash) -> Result<Value, RpcError>;
    fn get_passport_issuer_nonce(&self, issuer: &Address) -> Result<Value, RpcError>;
    fn submit_hub_registration(
        &mut self,
        registration: agora_types::HubRegistration,
    ) -> Result<Hash, RpcError>;
    fn get_hub_registration(&self, registration_id: &Hash) -> Result<Value, RpcError>;
    fn get_hub_coordinator_nonce(&self, coordinator: &Address) -> Result<Value, RpcError>;
    fn submit_grant_registration(
        &mut self,
        registration: agora_types::GrantRegistration,
    ) -> Result<Hash, RpcError>;
    fn get_grant_registration(&self, registration_id: &Hash) -> Result<Value, RpcError>;
    fn get_grant_registrar_nonce(&self, registrar: &Address) -> Result<Value, RpcError>;
    fn submit_mission_registration(
        &mut self,
        registration: agora_types::MissionRegistration,
    ) -> Result<Hash, RpcError>;
    fn get_mission_registration(&self, registration_id: &Hash) -> Result<Value, RpcError>;
    fn get_mission_sponsor_nonce(&self, sponsor: &Address) -> Result<Value, RpcError>;
    fn submit_treasury_disbursement(
        &mut self,
        spend: agora_types::TreasuryDisbursement,
    ) -> Result<Hash, RpcError>;
    fn get_treasury_disbursement(&self, disbursement_id: &Hash) -> Result<Value, RpcError>;
    fn get_treasury_nonce(&self, treasury: agora_types::TreasuryId) -> Result<Value, RpcError>;
    fn submit_vesting_unlock(
        &mut self,
        claim: agora_types::VestingUnlock,
    ) -> Result<Hash, RpcError>;
    fn get_vesting_unlock(&self, unlock_id: &Hash) -> Result<Value, RpcError>;
    fn get_vesting_nonce(&self, beneficiary: &Address) -> Result<Value, RpcError>;
    fn submit_civic_proposal(
        &mut self,
        proposal: agora_types::CivicProposalTx,
    ) -> Result<Hash, RpcError>;
    fn get_civic_proposal(&self, proposal_id: &Hash) -> Result<Value, RpcError>;
    fn get_civic_author_nonce(&self, author: &Address) -> Result<Value, RpcError>;
    fn list_civic_proposals(&self, limit: usize) -> Result<Value, RpcError>;
    fn submit_civic_vote(&mut self, vote: agora_types::CivicVoteTx) -> Result<Hash, RpcError>;
    fn get_civic_ballot(&self, proposal_id: &Hash, voter: &Address) -> Result<Value, RpcError>;
    fn get_civic_voter_nonce(&self, voter: &Address) -> Result<Value, RpcError>;
    fn get_civic_summary(&self) -> Result<Value, RpcError>;
    /// Admit a secp256k1-signed stake tx (bond/delegate/unbond/withdraw). Never mint-like.
    fn submit_stake_tx(&mut self, stake_tx: Value) -> Result<Value, RpcError>;

    // --- Civic governance / community ---
    fn get_constitution(&self) -> Result<Value, RpcError>;
    fn get_governance(&self) -> Result<Value, RpcError>;
    fn list_proposals(&self, limit: usize) -> Result<Value, RpcError>;
    fn get_proposal(&self, id: u64) -> Result<Value, RpcError>;
    fn list_offices(&self) -> Result<Value, RpcError>;
    fn list_forum_topics(&self, limit: usize) -> Result<Value, RpcError>;
    fn submit_proposal(
        &mut self,
        author: Address,
        title: String,
        summary: String,
        kind: ProposalKind,
        slot: u64,
    ) -> Result<Value, RpcError>;
    fn deposit_proposal(&mut self, id: u64, amount: u64) -> Result<Value, RpcError>;
    fn open_proposal_voting(&mut self, id: u64, slot: u64) -> Result<Value, RpcError>;
    fn cast_gov_vote(
        &mut self,
        id: u64,
        voter: Address,
        choice: VoteChoice,
        raw_balance: u64,
        total_supply: u64,
    ) -> Result<Value, RpcError>;
    fn tally_proposal(&mut self, id: u64) -> Result<Value, RpcError>;
    fn enter_proposal_timelock(&mut self, id: u64, slot: u64) -> Result<Value, RpcError>;
    fn execute_proposal(&mut self, id: u64, slot: u64) -> Result<Value, RpcError>;
    fn post_forum_topic(
        &mut self,
        author: Address,
        title: String,
        body: String,
        category: TopicCategory,
        slot: u64,
    ) -> Result<Value, RpcError>;
    fn ack_constitution(&mut self, address: Address, slot: u64) -> Result<Value, RpcError>;
    fn sponsor_proposal(&mut self, id: u64, who: Address) -> Result<Value, RpcError>;
    fn assent_proposal(&mut self, id: u64, who: Address) -> Result<Value, RpcError>;
}

/// In-memory ledger used by unit tests and the local faucet scaffold.
#[derive(Debug)]
pub struct InMemoryBackend {
    tips: Vec<Hash>,
    blocks: HashMap<Hash, Block>,
    balances: HashMap<Address, Amount>,
    ovl_accounts: HashMap<Address, (u64, u64)>,
    drc_accounts: HashMap<Address, (u64, u64)>,
    utxos: HashMap<OutPoint, TxOut>,
    mempool: HashMap<Hash, Transaction>,
    covenant_mempool: HashMap<Hash, TltCovenantTx>,
    da_mempool: HashMap<Hash, DataCommitmentAuthorization>,
    /// `tx_id` → `(block_id, index)` for confirmed txs.
    tx_index: HashMap<Hash, (Hash, u32)>,
    /// Covenant lane index, separate from v1 `tx_index`.
    covenant_index: HashMap<Hash, (Hash, u32)>,
    /// DA authorization index, separate from UTXO/covenant pointers.
    da_index: HashMap<Hash, (Hash, u32)>,
    /// Canonical exact-delivery receipts keyed by signed payment id.
    drc_payment_receipts: HashMap<Hash, DrcPaymentReceipt>,
    /// Recipient-scoped invoice key → signed payment id, mirroring canonical storage.
    drc_payment_invoice_index: HashMap<(Address, Hash), Hash>,
    /// Canonical DRC policy and shared account nonce for RPC tests.
    drc_account_policies: HashMap<Address, (DrcAccountPolicy, u64)>,
    /// Exact owner/source DepositAuth statuses for RPC tests.
    drc_deposit_preauths: HashMap<(Address, Address), DrcDepositPreauthStatus>,
    /// Live `(owner, ticket_sequence)` pairs for `agora_getDrcTicket` RPC tests.
    drc_live_tickets: HashSet<(Address, u64)>,
    /// Common live-object and accepted-operation indexes for dispatcher tests.
    drc_objects: HashMap<Hash, DrcLedgerObjectDescriptor>,
    drc_owner_objects: HashMap<Address, Vec<DrcLedgerObjectDescriptor>>,
    drc_operations: HashMap<Hash, DrcAcceptedOperationReceipt>,
    drc_transaction_operations: HashMap<Hash, Hash>,
    template_bits: u32,
    fund_nonce: u64,
    civic: Mutex<CivicSnapshot>,
}

impl Default for InMemoryBackend {
    fn default() -> Self {
        Self {
            tips: Vec::new(),
            blocks: HashMap::new(),
            balances: HashMap::new(),
            ovl_accounts: HashMap::new(),
            drc_accounts: HashMap::new(),
            utxos: HashMap::new(),
            mempool: HashMap::new(),
            covenant_mempool: HashMap::new(),
            da_mempool: HashMap::new(),
            tx_index: HashMap::new(),
            covenant_index: HashMap::new(),
            da_index: HashMap::new(),
            drc_payment_receipts: HashMap::new(),
            drc_payment_invoice_index: HashMap::new(),
            drc_account_policies: HashMap::new(),
            drc_deposit_preauths: HashMap::new(),
            drc_live_tickets: HashSet::new(),
            drc_objects: HashMap::new(),
            drc_owner_objects: HashMap::new(),
            drc_operations: HashMap::new(),
            drc_transaction_operations: HashMap::new(),
            template_bits: 0,
            fund_nonce: 0,
            civic: Mutex::new(CivicSnapshot::genesis(10_000)),
        }
    }
}

impl InMemoryBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn with_civic_mut<R>(
        &self,
        f: impl FnOnce(&mut CivicSnapshot) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let mut g = self
            .civic
            .lock()
            .map_err(|_| RpcError::Internal("civic lock poisoned".into()))?;
        f(&mut g)
    }

    fn with_civic<R>(
        &self,
        f: impl FnOnce(&CivicSnapshot) -> Result<R, RpcError>,
    ) -> Result<R, RpcError> {
        let g = self
            .civic
            .lock()
            .map_err(|_| RpcError::Internal("civic lock poisoned".into()))?;
        f(&g)
    }

    pub fn set_tips(&mut self, tips: Vec<Hash>) {
        self.tips = tips;
    }

    pub fn insert_drc_payment_receipt(&mut self, receipt: DrcPaymentReceipt) {
        if receipt.invoice_id != Hash::ZERO {
            self.drc_payment_invoice_index
                .insert((receipt.to, receipt.invoice_id), receipt.payment_id);
        }
        self.drc_payment_receipts
            .insert(receipt.payment_id, receipt);
    }

    pub fn insert_drc_account_policy(
        &mut self,
        account: Address,
        policy: DrcAccountPolicy,
        nonce: u64,
    ) {
        self.drc_account_policies.insert(account, (policy, nonce));
    }

    pub fn insert_drc_live_ticket(&mut self, owner: Address, ticket_sequence: u64) {
        self.drc_live_tickets.insert((owner, ticket_sequence));
    }

    pub fn insert_drc_object(&mut self, descriptor: DrcLedgerObjectDescriptor) {
        let owner_objects = self.drc_owner_objects.entry(descriptor.owner).or_default();
        owner_objects.retain(|existing| existing.object_id != descriptor.object_id);
        owner_objects.push(descriptor.clone());
        owner_objects.sort_by(|left, right| {
            left.kind
                .cmp(&right.kind)
                .then(left.object_id.cmp(&right.object_id))
        });
        self.drc_objects.insert(descriptor.object_id, descriptor);
    }

    pub fn insert_drc_operation_receipt(&mut self, receipt: DrcAcceptedOperationReceipt) {
        self.drc_transaction_operations
            .insert(receipt.historical_transaction_id, receipt.operation_id);
        self.drc_operations.insert(receipt.operation_id, receipt);
    }

    pub fn insert_drc_deposit_preauth(
        &mut self,
        owner: Address,
        authorized_source: Address,
        status: DrcDepositPreauthStatus,
    ) {
        self.drc_deposit_preauths
            .insert((owner, authorized_source), status);
    }

    pub fn set_ovl_account(&mut self, address: Address, balance: u64, nonce: u64) {
        self.ovl_accounts.insert(address, (balance, nonce));
    }

    pub fn set_drc_account(&mut self, address: Address, balance: u64, nonce: u64) {
        self.drc_accounts.insert(address, (balance, nonce));
    }

    pub fn insert_block(&mut self, block: Block) {
        let id = block.id();
        if !self.tips.contains(&id) {
            self.tips
                .retain(|t| !block.header.parents.iter().any(|p| p == t));
            self.tips.push(id);
        }
        for (index, tx) in block.transactions.iter().enumerate() {
            let tx_id = tx.tx_id();
            self.tx_index.insert(tx_id, (id, index as u32));
            self.mempool.remove(&tx_id);
        }
        for (index, tx) in block.tlt_covenants.iter().enumerate() {
            let tx_id = tx.tx_id();
            self.covenant_index.insert(tx_id, (id, index as u32));
            self.covenant_mempool.remove(&tx_id);
        }
        for (index, authorization) in block.data_commitments.iter().enumerate() {
            let auth_id = authorization.authorization_id();
            self.da_index.insert(auth_id, (id, index as u32));
            self.da_mempool.remove(&auth_id);
        }
        self.blocks.insert(id, block);
    }

    /// Shortest tip→block parent distance + 1 (BFS). `None` if unreachable.
    fn tip_confirmations(&self, block_id: &Hash) -> Option<u64> {
        use std::collections::{HashSet, VecDeque};
        let mut best: Option<u64> = None;
        for tip in &self.tips {
            let mut q = VecDeque::from([(*tip, 0u64)]);
            let mut seen = HashSet::from([*tip]);
            while let Some((hash, dist)) = q.pop_front() {
                if hash == *block_id {
                    let conf = dist + 1;
                    best = Some(best.map_or(conf, |b| b.min(conf)));
                    break;
                }
                if let Some(block) = self.blocks.get(&hash) {
                    for parent in &block.header.parents {
                        if seen.insert(*parent) {
                            q.push_back((*parent, dist + 1));
                        }
                    }
                }
            }
        }
        best
    }
}

impl RpcBackend for InMemoryBackend {
    fn dag_tips(&self) -> Vec<Hash> {
        self.tips.clone()
    }

    fn get_block(&self, hash: &Hash) -> Option<Block> {
        self.blocks.get(hash).cloned()
    }

    fn get_transaction(&self, tx_id: &Hash) -> Result<TxLookup, RpcError> {
        if let Some(tx) = self.mempool.get(tx_id) {
            return Ok(TxLookup::pending(tx.clone(), None));
        }
        if let Some((block_id, index)) = self.tx_index.get(tx_id).copied() {
            if let Some(block) = self.blocks.get(&block_id) {
                if let Some(tx) = block.transactions.get(index as usize) {
                    // In-memory backend: tip distance via ancestor walk when possible.
                    return match self.tip_confirmations(&block_id) {
                        Some(confirmations) => {
                            Ok(
                                TxLookup::confirmed(tx.clone(), block_id, index, confirmations)
                                    .with_block_merkle(block),
                            )
                        }
                        None => Ok(TxLookup::orphaned(tx.clone(), block_id, index)
                            .with_block_merkle(block)),
                    };
                }
            }
        }
        Ok(TxLookup::unknown(*tx_id))
    }

    fn get_mempool(&self, limit: usize) -> Result<Vec<MempoolEntry>, RpcError> {
        let mut entries: Vec<MempoolEntry> = self
            .mempool
            .iter()
            .map(|(tx_id, tx)| MempoolEntry {
                tx_id: *tx_id,
                fee: None,
                transaction: tx.clone(),
            })
            .collect();
        entries.sort_by(|a, b| a.tx_id.as_bytes().cmp(b.tx_id.as_bytes()));
        if entries.len() > limit {
            entries.truncate(limit);
        }
        Ok(entries)
    }

    fn get_node_info(&self) -> Result<NodeInfo, RpcError> {
        Ok(NodeInfo {
            network: "dev".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            peer_id: None,
            connected_peers: None,
            tip_count: self.tips.len(),
            mempool_count: self.mempool.len(),
            pow_algorithm: "test".into(),
            bits: self.template_bits,
            archival: true,
            hot_window: 0,
            allow_fund: true,
            miner_address: None,
            genesis_hash: self.tips.first().map(|h| h.to_hex()),
            chain_id: Some("agora-dev".into()),
            min_relay_fee: 1,
            trident_header_hash: None,
            artifact_identity: None,
            block_zero_commitment: None,
        })
    }

    fn estimate_fee(&self) -> Result<FeeEstimate, RpcError> {
        Ok(FeeEstimate {
            min_relay_fee: 1,
            suggested_fee: 1,
        })
    }

    fn submit_transaction(&mut self, tx: Transaction) -> Result<Hash, RpcError> {
        if tx.outputs.is_empty() {
            return Err(RpcError::Rejected("transaction has no outputs".into()));
        }
        let id = tx.tx_id();
        self.mempool.insert(id, tx);
        Ok(id)
    }

    fn submit_tlt_covenant(&mut self, tx: TltCovenantTx) -> Result<Hash, RpcError> {
        if tx.inputs.is_empty() {
            return Err(RpcError::Rejected(
                "covenant transaction has no inputs".into(),
            ));
        }
        let id = tx.tx_id();
        self.covenant_mempool.insert(id, tx);
        Ok(id)
    }

    fn get_tlt_covenant(&self, tx_id: &Hash) -> Result<TltCovenantLookup, RpcError> {
        if let Some(tx) = self.covenant_mempool.get(tx_id) {
            return Ok(TltCovenantLookup::pending(tx.clone(), None));
        }
        if let Some((block_id, index)) = self.covenant_index.get(tx_id).copied() {
            if let Some(block) = self.blocks.get(&block_id) {
                if let Some(tx) = block.tlt_covenants.get(index as usize) {
                    return match self.tip_confirmations(&block_id) {
                        Some(confirmations) => Ok(TltCovenantLookup::confirmed(
                            tx.clone(),
                            block_id,
                            index,
                            confirmations,
                        )),
                        None => Ok(TltCovenantLookup::orphaned(tx.clone(), block_id, index)),
                    };
                }
            }
        }
        Ok(TltCovenantLookup::unknown(*tx_id))
    }

    fn submit_data_commitment(
        &mut self,
        authorization: DataCommitmentAuthorization,
    ) -> Result<Hash, RpcError> {
        authorization
            .validate()
            .map_err(|err| RpcError::Rejected(format!("invalid data commitment: {err}")))?;
        if authorization.public_key.is_empty() || authorization.signature.is_empty() {
            return Err(RpcError::Rejected(
                "data commitment missing secp256k1 auth".into(),
            ));
        }
        let id = authorization.authorization_id();
        self.da_mempool.insert(id, authorization);
        Ok(id)
    }

    fn get_data_commitment(
        &self,
        authorization_id: Option<&Hash>,
        source: Option<DataCommitmentSource>,
        sequence: Option<u64>,
    ) -> Result<DataCommitmentLookup, RpcError> {
        if let Some(id) = authorization_id {
            if let Some(authorization) = self.da_mempool.get(id) {
                return Ok(DataCommitmentLookup::pending(authorization.clone(), true));
            }
            if let Some((block_id, index)) = self.da_index.get(id).copied() {
                if let Some(block) = self.blocks.get(&block_id) {
                    if let Some(authorization) = block.data_commitments.get(index as usize) {
                        let confirmations = self.tip_confirmations(&block_id);
                        return Ok(DataCommitmentLookup {
                            authorization_id: *id,
                            status: if confirmations.is_some() {
                                "confirmed".into()
                            } else {
                                "reverted".into()
                            },
                            block_id: Some(block_id),
                            index: Some(index),
                            confirmations,
                            finalized: false,
                            pow_work_met: confirmations.is_some(),
                            acceptance: Some("Accepted".into()),
                            lane_enabled: true,
                            authorization: Some(authorization.clone()),
                        });
                    }
                }
            }
            return Ok(DataCommitmentLookup::unknown(*id, true));
        }
        let Some(source) = source else {
            return Err(RpcError::InvalidParams(
                "authorization_id or source+sequence required".into(),
            ));
        };
        let Some(sequence) = sequence else {
            return Err(RpcError::InvalidParams(
                "authorization_id or source+sequence required".into(),
            ));
        };
        for authorization in self.da_mempool.values() {
            if authorization.commitment.source == source
                && authorization.commitment.sequence == sequence
            {
                return Ok(DataCommitmentLookup::pending(authorization.clone(), true));
            }
        }
        Ok(DataCommitmentLookup::unknown(Hash::ZERO, true))
    }

    fn submit_account_transfer(&mut self, _tx: AccountTransfer) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit account transfers".into(),
        ))
    }

    fn submit_ovl_execution(&mut self, _tx: OvlExecutionTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit OVL execution".into(),
        ))
    }

    fn submit_drc_payment(&mut self, _tx: DrcPaymentTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC payments".into(),
        ))
    }

    fn submit_drc_account_policy(&mut self, _tx: DrcAccountPolicyTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC account policies".into(),
        ))
    }

    fn submit_drc_deposit_preauth(&mut self, _tx: DrcDepositPreauthTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC deposit preauthorizations".into(),
        ))
    }

    fn submit_drc_regular_key(&mut self, _tx: DrcRegularKeyTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC regular-key operations".into(),
        ))
    }

    fn submit_drc_signer_list(&mut self, _tx: DrcSignerListTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC signer-list operations".into(),
        ))
    }

    fn submit_drc_ticket_create(&mut self, _tx: DrcTicketCreateTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC ticket creates".into(),
        ))
    }

    fn submit_drc_escrow_create(&mut self, _tx: DrcEscrowCreateTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC escrow creates".into(),
        ))
    }

    fn submit_drc_escrow_finish(&mut self, _tx: DrcEscrowFinishTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC escrow finishes".into(),
        ))
    }

    fn submit_drc_escrow_cancel(&mut self, _tx: DrcEscrowCancelTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC escrow cancels".into(),
        ))
    }

    fn submit_drc_check_create(&mut self, _tx: DrcCheckCreateTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC check creates".into(),
        ))
    }

    fn submit_drc_check_cash(&mut self, _tx: DrcCheckCashTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC check cashes".into(),
        ))
    }

    fn submit_drc_check_cancel(&mut self, _tx: DrcCheckCancelTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC check cancels".into(),
        ))
    }

    fn get_drc_ticket(&self, owner: &Address, ticket_sequence: u64) -> Result<Value, RpcError> {
        if *owner == Address::ZERO {
            return Err(RpcError::InvalidParams("zero DRC ticket owner".into()));
        }
        let live = self.drc_live_tickets.contains(&(*owner, ticket_sequence));
        Ok(if live {
            json!({
                "owner": owner.to_bech32(),
                "ticket_sequence": ticket_sequence,
                "status": "live",
            })
        } else {
            json!({
                "owner": owner.to_bech32(),
                "ticket_sequence": ticket_sequence,
                "status": "unknown",
            })
        })
    }

    fn get_drc_escrow(&self, escrow_id: &Hash) -> Result<Value, RpcError> {
        if *escrow_id == Hash::ZERO {
            return Err(RpcError::InvalidParams("zero DRC escrow id".into()));
        }
        Ok(json!({
            "escrow_id": escrow_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_escrow_receipt(&self, escrow_id: &Hash) -> Result<Value, RpcError> {
        if *escrow_id == Hash::ZERO {
            return Err(RpcError::InvalidParams("zero DRC escrow id".into()));
        }
        Ok(json!({
            "escrow_id": escrow_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_check(&self, check_id: &Hash) -> Result<Value, RpcError> {
        if *check_id == Hash::ZERO {
            return Err(RpcError::InvalidParams("zero DRC check id".into()));
        }
        Ok(json!({
            "check_id": check_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_check_receipt(&self, check_id: &Hash) -> Result<Value, RpcError> {
        if *check_id == Hash::ZERO {
            return Err(RpcError::InvalidParams("zero DRC check id".into()));
        }
        Ok(json!({
            "check_id": check_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn submit_drc_payment_channel_create(
        &mut self,
        _tx: DrcPaymentChannelCreateTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC payment channel creates".into(),
        ))
    }

    fn submit_drc_payment_channel_fund(
        &mut self,
        _tx: DrcPaymentChannelFundTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC payment channel funds".into(),
        ))
    }

    fn submit_drc_payment_channel_claim(
        &mut self,
        _tx: DrcPaymentChannelClaimTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC payment channel claims".into(),
        ))
    }

    fn submit_drc_payment_channel_close(
        &mut self,
        _tx: DrcPaymentChannelCloseTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC payment channel closes".into(),
        ))
    }

    fn get_drc_payment_channel(&self, channel_id: &Hash) -> Result<Value, RpcError> {
        if *channel_id == Hash::ZERO {
            return Err(RpcError::InvalidParams(
                "zero DRC payment channel id".into(),
            ));
        }
        Ok(json!({
            "channel_id": channel_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_payment_channel_receipt(&self, channel_id: &Hash) -> Result<Value, RpcError> {
        if *channel_id == Hash::ZERO {
            return Err(RpcError::InvalidParams(
                "zero DRC payment channel id".into(),
            ));
        }
        Ok(json!({
            "channel_id": channel_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_payment_channel_fund_event(&self, fund_tx_id: &Hash) -> Result<Value, RpcError> {
        if *fund_tx_id == Hash::ZERO {
            return Err(RpcError::InvalidParams(
                "zero DRC payment channel fund tx id".into(),
            ));
        }
        Ok(json!({
            "fund_tx_id": fund_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_payment_channel_claim_event(&self, claim_tx_id: &Hash) -> Result<Value, RpcError> {
        if *claim_tx_id == Hash::ZERO {
            return Err(RpcError::InvalidParams(
                "zero DRC payment channel claim tx id".into(),
            ));
        }
        Ok(json!({
            "claim_tx_id": claim_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_payment_channel_schedule_event(
        &self,
        close_tx_id: &Hash,
    ) -> Result<Value, RpcError> {
        if *close_tx_id == Hash::ZERO {
            return Err(RpcError::InvalidParams(
                "zero DRC payment channel close tx id".into(),
            ));
        }
        Ok(json!({
            "close_tx_id": close_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn verify_drc_payment_channel_claim(
        &self,
        channel_id: &Hash,
        _cumulative_authorized: Amount,
        _channel_claim_signature: &[u8],
    ) -> Result<Value, RpcError> {
        if *channel_id == Hash::ZERO {
            return Err(RpcError::InvalidParams(
                "zero DRC payment channel id".into(),
            ));
        }
        Err(RpcError::Rejected(
            "in-memory backend cannot verify payment channel claims".into(),
        ))
    }

    fn submit_drc_trust_line_set(&mut self, _tx: DrcTrustLineSetTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit trust line sets".into(),
        ))
    }

    fn submit_drc_issued_transfer(&mut self, _tx: DrcIssuedTransferTx) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit issued transfers".into(),
        ))
    }

    fn get_drc_trust_line(
        &self,
        _holder: &Address,
        _asset: &agora_types::IssuedAssetId,
    ) -> Result<Value, RpcError> {
        Ok(json!({ "status": "unknown" }))
    }

    fn get_drc_issuer_liability(
        &self,
        asset: &agora_types::IssuedAssetId,
    ) -> Result<Value, RpcError> {
        asset
            .validate()
            .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
        Ok(json!({ "status": "unknown", "outstanding": "0" }))
    }

    fn get_drc_issued_transfer_receipt(&self, transfer_tx_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "transfer_tx_id": transfer_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn submit_drc_issued_asset_policy_set(
        &mut self,
        _tx: agora_types::DrcIssuedAssetPolicySetTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit issued asset policy".into(),
        ))
    }

    fn submit_drc_trust_line_issuer_control(
        &mut self,
        _tx: agora_types::DrcTrustLineIssuerControlTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit issuer control".into(),
        ))
    }

    fn submit_drc_issued_clawback(
        &mut self,
        _tx: agora_types::DrcIssuedClawbackTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit clawback".into(),
        ))
    }

    fn get_drc_issued_asset_policy(
        &self,
        _asset: &agora_types::IssuedAssetId,
    ) -> Result<Value, RpcError> {
        Ok(json!({ "status": "unknown" }))
    }

    fn get_drc_issued_asset_policy_receipt(
        &self,
        policy_set_tx_id: &Hash,
    ) -> Result<Value, RpcError> {
        Ok(json!({
            "policy_set_tx_id": policy_set_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_trust_line_issuer_control_receipt(
        &self,
        control_tx_id: &Hash,
    ) -> Result<Value, RpcError> {
        Ok(json!({
            "control_tx_id": control_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn submit_drc_offer_create(
        &mut self,
        _tx: agora_types::DrcOfferCreateTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC offers".into(),
        ))
    }

    fn submit_drc_offer_cancel(
        &mut self,
        _tx: agora_types::DrcOfferCancelTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit DRC offers".into(),
        ))
    }

    fn get_drc_offer(&self, offer_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "offer_id": offer_id.to_hex(),
            "status": "unknown",
            "simulated_fill": false,
        }))
    }

    fn get_drc_account_offers(
        &self,
        account: &Address,
        _cursor: Option<agora_types::DrcOfferCursor>,
        _limit: Option<usize>,
    ) -> Result<Value, RpcError> {
        Ok(json!({
            "account": account.to_hex(),
            "offers": [],
            "simulated_fill": false,
        }))
    }

    fn get_drc_book_offers(
        &self,
        _book: &agora_types::DrcOfferBook,
        _cursor: Option<agora_types::DrcOfferBookCursor>,
        _limit: Option<usize>,
    ) -> Result<Value, RpcError> {
        Ok(json!({
            "offers": [],
            "simulated_fill": false,
        }))
    }

    fn get_drc_issued_clawback_receipt(&self, clawback_tx_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "clawback_tx_id": clawback_tx_id.to_hex(),
            "status": "unknown",
        }))
    }

    fn get_drc_object(
        &self,
        object_id: &Hash,
    ) -> Result<Option<DrcLedgerObjectDescriptor>, RpcError> {
        Ok(self.drc_objects.get(object_id).cloned())
    }

    fn get_drc_account_objects(
        &self,
        owner: &Address,
        kind: Option<DrcLedgerObjectKind>,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<DrcLedgerObjectPage, RpcError> {
        if cursor.is_some() {
            return Err(RpcError::InvalidParams(
                "in-memory DRC object fixture does not support cursors".into(),
            ));
        }
        if !(1..=100).contains(&limit) {
            return Err(RpcError::InvalidParams(
                "DRC account-object limit must be 1..=100".into(),
            ));
        }
        let objects = self
            .drc_owner_objects
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|descriptor| kind.is_none_or(|filter| descriptor.kind == filter))
            .take(limit)
            .cloned()
            .collect();
        Ok(DrcLedgerObjectPage {
            owner: *owner,
            kind,
            objects,
            next_cursor: None,
        })
    }

    fn get_drc_operation(
        &self,
        operation_id: &Hash,
    ) -> Result<Option<DrcAcceptedOperationReceipt>, RpcError> {
        Ok(self.drc_operations.get(operation_id).cloned())
    }

    fn get_drc_transaction(
        &self,
        transaction_id: &Hash,
    ) -> Result<Option<DrcAcceptedOperationReceipt>, RpcError> {
        Ok(self
            .drc_transaction_operations
            .get(transaction_id)
            .and_then(|operation_id| self.drc_operations.get(operation_id))
            .cloned())
    }

    fn get_drc_account_policy(
        &self,
        account: &Address,
    ) -> Result<Option<(DrcAccountPolicy, u64)>, RpcError> {
        Ok(self.drc_account_policies.get(account).copied())
    }

    fn get_drc_deposit_preauth(
        &self,
        owner: &Address,
        authorized_source: &Address,
    ) -> Result<Option<DrcDepositPreauthStatus>, RpcError> {
        Ok(self
            .drc_deposit_preauths
            .get(&(*owner, *authorized_source))
            .copied())
    }

    fn get_drc_account_keys(
        &self,
        _account: &Address,
    ) -> Result<Option<(Option<Address>, u64)>, RpcError> {
        Ok(None)
    }

    fn get_drc_account_signer_list(
        &self,
        _account: &Address,
    ) -> Result<Option<(u32, u32, u64)>, RpcError> {
        Ok(None)
    }

    fn get_drc_payment(&self, payment_id: &Hash) -> Result<Option<DrcPaymentReceipt>, RpcError> {
        Ok(self.drc_payment_receipts.get(payment_id).cloned())
    }

    fn get_drc_payment_by_invoice(
        &self,
        recipient: &Address,
        invoice_id: &Hash,
    ) -> Result<Option<DrcPaymentReceipt>, RpcError> {
        if *invoice_id == Hash::ZERO {
            return Ok(None);
        }
        let Some(payment_id) = self
            .drc_payment_invoice_index
            .get(&(*recipient, *invoice_id))
        else {
            return Ok(None);
        };
        let receipt = self
            .drc_payment_receipts
            .get(payment_id)
            .ok_or_else(|| RpcError::Internal("DRC invoice index is missing its receipt".into()))?;
        if receipt.to != *recipient
            || receipt.invoice_id != *invoice_id
            || receipt.payment_id != *payment_id
        {
            return Err(RpcError::Internal(
                "DRC invoice index does not match receipt routing".into(),
            ));
        }
        Ok(Some(receipt.clone()))
    }

    fn get_balance(&self, address: &Address) -> Amount {
        self.balances.get(address).copied().unwrap_or(Amount::ZERO)
    }

    fn get_account_balances(&self, address: &Address) -> Result<AccountBalances, RpcError> {
        let (ovl, ovl_nonce) = self.ovl_accounts.get(address).copied().unwrap_or((0, 0));
        let (drc, drc_nonce) = self.drc_accounts.get(address).copied().unwrap_or((0, 0));
        Ok(AccountBalances {
            tlt: self.get_balance(address).as_base_units(),
            ovl,
            ovl_nonce,
            drc,
            drc_nonce,
        })
    }

    fn get_utxos(&self, address: &Address) -> Result<Vec<UtxoEntry>, RpcError> {
        Ok(self
            .utxos
            .iter()
            .filter(|(_, out)| &out.address == address)
            .map(|(op, out)| UtxoEntry {
                outpoint: *op,
                value: out.value,
            })
            .collect())
    }

    fn fund_address(&mut self, address: Address, amount: Amount) -> Result<Amount, RpcError> {
        if amount.as_base_units() == 0 {
            return Err(RpcError::InvalidParams("amount must be > 0".into()));
        }
        self.fund_nonce = self.fund_nonce.saturating_add(1);
        let tx_id = Hash::hash_borsh(&(
            b"agora_fund_mem",
            address,
            amount.as_base_units(),
            self.fund_nonce,
        ));
        let op = OutPoint { tx_id, index: 0 };
        self.utxos.insert(
            op,
            TxOut {
                value: amount,
                address,
            },
        );
        let entry = self.balances.entry(address).or_insert(Amount::ZERO);
        *entry = entry
            .checked_add(amount)
            .ok_or_else(|| RpcError::Internal("balance overflow".into()))?;
        Ok(*entry)
    }

    fn get_block_template(&self) -> Result<Block, RpcError> {
        Ok(Block {
            header: BlockHeader {
                version: 1,
                parents: self.tips.clone(),
                timestamp_ms: 0,
                bits: self.template_bits,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: vec![],
            account_transfers: vec![],
            stake_ops: vec![],
            ovl_executions: vec![],
            drc_payments: vec![],
            data_commitments: vec![],
            drc_account_policies: vec![],
            drc_deposit_preauths: vec![],
            drc_regular_keys: vec![],
            drc_signer_lists: vec![],
            drc_ticket_creates: vec![],
            drc_escrow_creates: vec![],
            drc_escrow_finishes: vec![],
            drc_escrow_cancels: vec![],
            drc_check_creates: vec![],
            drc_check_cashes: vec![],
            drc_check_cancels: vec![],
            drc_payment_channel_creates: vec![],
            drc_payment_channel_funds: vec![],
            drc_payment_channel_claims: vec![],
            drc_payment_channel_closes: vec![],
            drc_trust_line_sets: vec![],
            drc_issued_transfers: vec![],
            drc_issued_asset_policy_sets: vec![],
            drc_trust_line_issuer_controls: vec![],
            drc_issued_clawbacks: vec![],
            drc_offer_creates: vec![],
            drc_offer_cancels: vec![],
            drc_multisign_attachments: vec![],
            tlt_covenants: Vec::new(),
            passport_attestations: Vec::new(),
            hub_registrations: Vec::new(),
            grant_registrations: Vec::new(),
            mission_registrations: Vec::new(),
            treasury_disbursements: Vec::new(),
            vesting_unlocks: Vec::new(),
            civic_proposals: Vec::new(),
            civic_votes: Vec::new(),
        })
    }

    fn submit_block(&mut self, block: Block) -> Result<Hash, RpcError> {
        let id = block.id();
        self.insert_block(block);
        Ok(id)
    }

    fn get_finality(&self, _block_hash: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "state": "Proposed",
            "pow_work_met": false,
            "finalized": false,
            "note": "in-memory backend has no finality store",
        }))
    }

    fn get_finalized_tip(&self) -> Result<Value, RpcError> {
        Ok(json!({ "blue_score": null }))
    }

    fn submit_attestation(&mut self, _attestation: Value) -> Result<Value, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit attestations".into(),
        ))
    }

    fn get_validator_set(&self, asset: &str, _epoch: Option<u64>) -> Result<Value, RpcError> {
        Ok(json!({
            "asset": asset,
            "validators": [],
            "total_active_stake": 0,
        }))
    }

    fn get_validator(&self, asset: &str, operator: &Address) -> Result<Value, RpcError> {
        Err(RpcError::NotFound(format!(
            "validator {}/{}",
            asset,
            operator.to_bech32()
        )))
    }

    fn get_reward_pool(&self, asset: &str) -> Result<Value, RpcError> {
        Ok(json!({ "asset": asset, "amount": 0 }))
    }

    fn get_native_asset_supply(&self, asset: &str) -> Result<Value, RpcError> {
        let ticker = match asset.trim().to_ascii_uppercase().as_str() {
            "TLT" => "TLT",
            "OVL" => "OVL",
            "DRC" => "DRC",
            other => {
                return Err(RpcError::InvalidParams(format!(
                    "native asset must be TLT, OVL, or DRC, got {other}"
                )));
            }
        };
        Ok(json!({
            "asset": ticker,
            "maximum_supply": "0",
            "issued_supply": "0",
            "burned_supply": "0",
            "net_supply": "0",
        }))
    }

    fn get_protocol_treasuries(&self) -> Result<Value, RpcError> {
        Ok(json!({
            "maturity": "Scaffold",
            "treasuries": [],
        }))
    }

    fn get_community_registry(&self, _limit: usize) -> Result<Value, RpcError> {
        Ok(json!({
            "maturity": "Scaffold",
            "consensus_mutations_active": false,
            "hubs": [],
            "passport_attestations": [],
            "grants": [],
            "missions": [],
        }))
    }

    fn submit_passport_attestation(
        &mut self,
        _attestation: agora_types::PassportAttestation,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit passport attestations".into(),
        ))
    }

    fn get_passport_attestation(&self, attestation_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "attestation_id": attestation_id.to_hex(),
            "status": "unknown",
            "attestation": null,
        }))
    }

    fn get_passport_issuer_nonce(&self, issuer: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "issuer": issuer.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn submit_hub_registration(
        &mut self,
        _registration: agora_types::HubRegistration,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit hub registrations".into(),
        ))
    }

    fn get_hub_registration(&self, registration_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "registration_id": registration_id.to_hex(),
            "status": "unknown",
            "hub": null,
        }))
    }

    fn get_hub_coordinator_nonce(&self, coordinator: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "coordinator": coordinator.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn submit_grant_registration(
        &mut self,
        _registration: agora_types::GrantRegistration,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit grant registrations".into(),
        ))
    }

    fn get_grant_registration(&self, registration_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "registration_id": registration_id.to_hex(),
            "status": "unknown",
            "grant": null,
        }))
    }

    fn get_grant_registrar_nonce(&self, registrar: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "registrar": registrar.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn submit_mission_registration(
        &mut self,
        _registration: agora_types::MissionRegistration,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit mission registrations".into(),
        ))
    }

    fn get_mission_registration(&self, registration_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "registration_id": registration_id.to_hex(),
            "status": "unknown",
            "mission": null,
        }))
    }

    fn get_mission_sponsor_nonce(&self, sponsor: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "sponsor": sponsor.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn submit_treasury_disbursement(
        &mut self,
        _spend: agora_types::TreasuryDisbursement,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit treasury disbursements".into(),
        ))
    }

    fn get_treasury_disbursement(&self, disbursement_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "disbursement_id": disbursement_id.to_hex(),
            "status": "unknown",
            "disbursement": null,
        }))
    }

    fn get_treasury_nonce(&self, treasury: agora_types::TreasuryId) -> Result<Value, RpcError> {
        Ok(json!({
            "treasury": treasury.as_str(),
            "nonce": 0u64,
        }))
    }

    fn submit_vesting_unlock(
        &mut self,
        _claim: agora_types::VestingUnlock,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit vesting unlocks".into(),
        ))
    }

    fn get_vesting_unlock(&self, unlock_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "unlock_id": unlock_id.to_hex(),
            "status": "unknown",
            "unlock": null,
        }))
    }

    fn get_vesting_nonce(&self, beneficiary: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "beneficiary": beneficiary.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn submit_civic_proposal(
        &mut self,
        _proposal: agora_types::CivicProposalTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit civic proposals".into(),
        ))
    }

    fn get_civic_proposal(&self, proposal_id: &Hash) -> Result<Value, RpcError> {
        Ok(json!({
            "proposal_id": proposal_id.to_hex(),
            "status": "unknown",
            "proposal": null,
        }))
    }

    fn get_civic_author_nonce(&self, author: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "author": author.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn list_civic_proposals(&self, _limit: usize) -> Result<Value, RpcError> {
        Ok(json!({ "proposals": [] }))
    }

    fn submit_civic_vote(
        &mut self,
        _vote: agora_types::CivicVoteTx,
    ) -> Result<Hash, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not admit civic votes".into(),
        ))
    }

    fn get_civic_ballot(&self, proposal_id: &Hash, voter: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "proposal_id": proposal_id.to_hex(),
            "voter": voter.to_hex(),
            "status": "unknown",
            "ballot": null,
        }))
    }

    fn get_civic_voter_nonce(&self, voter: &Address) -> Result<Value, RpcError> {
        Ok(json!({
            "voter": voter.to_hex(),
            "nonce": 0u64,
        }))
    }

    fn get_civic_summary(&self) -> Result<Value, RpcError> {
        Ok(json!({
            "version": 1u32,
            "root": Hash::ZERO.to_hex(),
            "proposal_count": 0u64,
            "ballot_count": 0u64,
        }))
    }

    fn submit_stake_tx(&mut self, _stake_tx: Value) -> Result<Value, RpcError> {
        Err(RpcError::Rejected(
            "in-memory backend does not apply stake txs".into(),
        ))
    }

    fn get_constitution(&self) -> Result<Value, RpcError> {
        self.with_civic(|snap| {
            Ok(json!({
                "id": snap.governance.constitution.id,
                "content_hash": snap.governance.constitution.content_hash_hex(),
                "body_markdown": snap.governance.constitution.body_markdown,
            }))
        })
    }

    fn get_governance(&self) -> Result<Value, RpcError> {
        self.with_civic(|snap| Ok(civic_overview_json(snap)))
    }

    fn list_proposals(&self, limit: usize) -> Result<Value, RpcError> {
        self.with_civic(|snap| Ok(list_proposals_json(&snap.governance, limit)))
    }

    fn get_proposal(&self, id: u64) -> Result<Value, RpcError> {
        self.with_civic(|snap| {
            let p = snap
                .governance
                .proposal(id)
                .ok_or_else(|| RpcError::NotFound(format!("proposal {id}")))?;
            Ok(proposal_json(p))
        })
    }

    fn list_offices(&self) -> Result<Value, RpcError> {
        self.with_civic(|snap| {
            Ok(json!({
                "offices": snap.governance.offices.seats.iter().map(office_json).collect::<Vec<_>>(),
            }))
        })
    }

    fn list_forum_topics(&self, limit: usize) -> Result<Value, RpcError> {
        self.with_civic(|snap| Ok(list_topics_json(&snap.community, limit)))
    }

    fn submit_proposal(
        &mut self,
        author: Address,
        title: String,
        summary: String,
        kind: ProposalKind,
        slot: u64,
    ) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            let id = snap
                .governance
                .submit_proposal(author, title, summary, kind, slot)
                .map_err(map_gov)?;
            Ok(json!({ "proposal_id": id }))
        })
    }

    fn deposit_proposal(&mut self, id: u64, amount: u64) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance.add_deposit(id, amount).map_err(map_gov)?;
            let p = snap
                .governance
                .proposal(id)
                .ok_or_else(|| RpcError::NotFound(format!("proposal {id}")))?;
            Ok(json!({ "proposal_id": id, "deposit": p.deposit }))
        })
    }

    fn open_proposal_voting(&mut self, id: u64, slot: u64) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance.open_voting(id, slot).map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "status": "voting" }))
        })
    }

    fn cast_gov_vote(
        &mut self,
        id: u64,
        voter: Address,
        choice: VoteChoice,
        raw_balance: u64,
        total_supply: u64,
    ) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance
                .cast_vote(id, voter, choice, raw_balance, total_supply)
                .map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "voted": true }))
        })
    }

    fn tally_proposal(&mut self, id: u64) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            let status = snap.governance.tally(id).map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "status": status }))
        })
    }

    fn enter_proposal_timelock(&mut self, id: u64, slot: u64) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance.enter_timelock(id, slot).map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "status": "timelock" }))
        })
    }

    fn execute_proposal(&mut self, id: u64, slot: u64) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance.execute(id, slot).map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "status": "executed" }))
        })
    }

    fn post_forum_topic(
        &mut self,
        author: Address,
        title: String,
        body: String,
        category: TopicCategory,
        slot: u64,
    ) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            let id = snap
                .community
                .post_topic(author, title, body, category, slot)
                .map_err(map_gov)?;
            Ok(json!({ "topic_id": id }))
        })
    }

    fn ack_constitution(&mut self, address: Address, slot: u64) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            let id = snap.governance.constitution.id.clone();
            let hash = snap.governance.constitution.content_hash_hex();
            snap.community
                .acknowledge_constitution(address, id.clone(), hash.clone(), slot);
            Ok(json!({
                "address": address.to_bech32(),
                "constitution_id": id,
                "constitution_hash": hash,
                "acked": true,
            }))
        })
    }

    fn sponsor_proposal(&mut self, id: u64, who: Address) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance
                .sponsor_as_tamias(id, who)
                .map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "sponsored": true }))
        })
    }

    fn assent_proposal(&mut self, id: u64, who: Address) -> Result<Value, RpcError> {
        self.with_civic_mut(|snap| {
            snap.governance
                .record_archon_assent(id, who)
                .map_err(map_gov)?;
            Ok(json!({ "proposal_id": id, "assented": true }))
        })
    }
}

fn map_gov(err: agora_governance::GovernanceError) -> RpcError {
    RpcError::Rejected(err.to_string())
}

#[cfg(test)]
mod merkle_proof_tests {
    use super::*;
    use agora_types::{verify_tlt_tx_merkle, BlockHeader};

    fn utxo(nonce: u64) -> Transaction {
        Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(nonce + 1),
                address: Address::ZERO,
            }],
            nonce,
        )
    }

    #[test]
    fn two_tx_proof_verifies_and_binds_utxo_header() {
        let txs = vec![utxo(1), utxo(2)];
        let merkle = tlt_tx_merkle_root(&txs.iter().map(Transaction::tx_id).collect::<Vec<_>>());
        let block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: merkle,
            },
            txs,
        );
        let proof = tlt_inclusion_from_block(&block, 1).expect("leaf 1");
        assert_eq!(proof.index, 1);
        assert_eq!(proof.tx_id, block.transactions[1].tx_id());
        assert_eq!(proof.tx_merkle_root, merkle);
        assert!(proof.header_binds_tx_merkle);
        assert!(verify_tlt_tx_merkle(
            &proof.tx_merkle_root,
            &agora_types::TltTxMerkleProof {
                index: proof.index,
                tx_id: proof.tx_id,
                siblings: proof.siblings.clone(),
            }
        ));
        assert!(tlt_inclusion_from_block(&block, 2).is_none());
    }

    #[test]
    fn wrapped_header_does_not_bind_utxo_merkle() {
        let txs = vec![utxo(3)];
        let merkle = tlt_tx_merkle_root(&[txs[0].tx_id()]);
        let block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash([9; 32]),
            },
            txs,
        );
        let proof = tlt_inclusion_from_block(&block, 0).expect("leaf 0");
        assert_eq!(proof.tx_merkle_root, merkle);
        assert_eq!(proof.header_tx_root, Hash([9; 32]));
        assert!(!proof.header_binds_tx_merkle);
    }
}

//! Apply / revert consensus-ordered blocks against multi-lane Trident state.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use agora_crypto::{address_from_pubkey, signer_address, verify_transaction_bound, PublicKeyBytes};
use agora_types::{
    da_fee_change_outpoint, Address, Amount, Block, Hash, NativeAssetId, OutPoint, Transaction,
    TransactionAcceptance, TxOut, DA_INCLUSION_FEE_TLT,
};
use borsh::{BorshDeserialize, BorshSerialize};

use crate::{
    acceptance::BlockAcceptanceRecord,
    accounts::{
        apply_account_transfer_checked, load_account, put_account_into, AccountJournal,
        AccountState,
    },
    apply_civic_proposal_into, apply_civic_vote_into, apply_treasury_disbursement_into,
    apply_vesting_unlock_into, civic_author_nonce_key, civic_ballot_record_key,
    civic_proposal_record_key, civic_summary_key, civic_voter_nonce_key,
    columns::ColumnFamily,
    data_availability::{apply_data_commitment, revert_data_commitment_meta_into},
    drc_check::{
        apply_drc_check_cancel, apply_drc_check_cash, apply_drc_check_create,
        check_meta_keys_for_create, check_meta_keys_for_settlement, load_drc_check_live,
    },
    drc_deposit_preauth::{apply_drc_deposit_preauth, drc_deposit_preauth_meta_keys},
    drc_escrow::{
        apply_drc_escrow_cancel, apply_drc_escrow_create, apply_drc_escrow_finish,
        escrow_meta_keys_for_create, escrow_meta_keys_for_settlement, load_drc_escrow_live,
    },
    drc_issued_controls::{
        apply_drc_issued_asset_policy_set, apply_drc_issued_clawback,
        apply_drc_trust_line_issuer_control, issued_controls_meta_keys_for_clawback,
        issued_controls_meta_keys_for_issuer_control, issued_controls_meta_keys_for_policy,
    },
    drc_master_key_recovery::assert_drc_recovery_invariant,
    drc_offer::{apply_drc_offer_cancel, apply_drc_offer_create, DrcOfferApplyLimits},
    drc_payment_channel::{
        apply_drc_payment_channel_claim, apply_drc_payment_channel_close,
        apply_drc_payment_channel_create, apply_drc_payment_channel_fund,
        load_drc_payment_channel_live, payment_channel_meta_keys_for_claim,
        payment_channel_meta_keys_for_create, payment_channel_meta_keys_for_fund,
        payment_channel_meta_keys_for_mutating, payment_channel_meta_keys_for_schedule_close,
    },
    drc_policy::{apply_drc_account_policy, drc_account_policy_meta_keys},
    drc_regular_key::{apply_drc_regular_key, drc_regular_key_meta_keys},
    drc_signer_list::{apply_drc_signer_list, drc_signer_list_meta_keys},
    drc_ticket::{apply_drc_ticket_create, drc_ticket_meta_keys},
    drc_trust_line::{
        apply_drc_issued_transfer, apply_drc_trust_line_set, issued_transfer_meta_keys,
        trust_line_set_meta_keys,
    },
    execution::{apply_ovl_execution_with_block, OvlSelectedOrder},
    ovl_evm_state::OVL_EVM_WORLD_KEY,
    payments::{apply_drc_payment_with_blue_score, payment_meta_keys},
    register_passport_attestation_into, register_signed_grant_into, register_signed_hub_into,
    register_signed_mission_into,
    staking::{
        apply_signed_stake_tx, credit_fee_share_to_reward_pool, reward_pool_meta_key,
        snapshot_meta_keys, stake_meta_keys_touched, StakingParams,
    },
    store::WriteBatch,
    supply::{burn_drc_fee_into, burn_tlt_fee_into, burned_supply_key},
    treasury_balance_key, treasury_disbursement_record_key, treasury_nonce_record_key,
    utxo::outpoint_key,
    vesting_claim_record_key, vesting_nonce_record_key, vesting_unlocked_record_key, StateError,
    StateStore,
};

/// Result of applying one block's UTXO transition (journal + typed acceptance + batch).
pub struct BlockApplyResult {
    pub journal: UtxoJournal,
    pub acceptance: BlockAcceptanceRecord,
    pub batch: WriteBatch,
}

/// Network domain for transaction signatures (`chain_id` + genesis).
///
/// `data_availability_network_fingerprint` is bound on default Experimental
/// boot. `None` rejects DA admission (signing-context error, not a fee
/// placeholder). Accepted DA authorizations burn [`DA_INCLUSION_FEE_TLT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxAuthContext {
    pub chain_id: String,
    pub genesis: Hash,
    pub data_availability_network_fingerprint: Option<Hash>,
}

/// Journal of block mutations so a failed admission / reorg can roll back.
///
/// Accounting fields (`fees`, `subsidy`, `coinbase_total`) are persisted so unapply
/// never reverse-engineers fees from spent/created lists (which omit same-block
/// parent→child package edges). Account/stake lane snapshots restore OVL/DRC Meta.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UtxoJournal {
    /// Outputs removed while applying (for revert: re-insert).
    pub spent: Vec<(OutPoint, TxOut)>,
    /// Outpoints created while applying (for revert: delete).
    pub created: Vec<OutPoint>,
    /// Exact transfer fee total (`Σ in − out`) for this block (TLT UTXO lane).
    pub fees: u64,
    /// Exact coinbase subsidy (`coinbase_total − fees`) credited to issued supply.
    pub subsidy: u64,
    /// Sum of coinbase outputs.
    pub coinbase_total: u64,
    /// OVL/DRC account states before Accepted account/stake lane ops.
    pub account_before: Vec<(NativeAssetId, Address, AccountState)>,
    /// Meta snapshots before Accepted stake ops and account-lane fee settlement.
    pub stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// DRC payment duplicate/invoice/outbox/receipt keys before Accepted payments.
    pub payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// DA commitment/index and operator replay keys before Accepted commitments.
    pub data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Recipient policy keys before Accepted DRC account-policy operations.
    pub drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Address-preauthorization keys before Accepted grant/revoke operations.
    pub drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Regular-key keys before Accepted rotation operations.
    pub drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Signer-list keys before Accepted list operations.
    pub drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// DRC ticket-set keys before Accepted ticket-create operations.
    pub drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// DRC escrow live/settlement keys before Accepted escrow operations.
    pub drc_escrow_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// DRC check live/settlement keys before Accepted check operations.
    pub drc_check_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    pub drc_payment_channel_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    pub drc_trust_line_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Common DRC object/owner/accepted-operation index keys before this block.
    pub drc_ledger_index_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Offer live, index, reserve, sequence, and receipt keys before Accepted offers.
    pub drc_offer_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Script outputs created by this block's covenant lane (revert deletes them).
    pub tlt_covenant_created: Vec<OutPoint>,
    /// Script outputs spent by this block's covenant lane (revert restores them).
    pub tlt_covenant_spent: Vec<(OutPoint, crate::tlt_covenant::TltCovenantUtxoRecord)>,
    /// Community passport / hub / grant / mission keys before Accepted signed writes.
    pub passport_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Journal layout before the offer lane. Trailing offer snapshots must not be
/// required to decode blocks applied under the ledger-index schema.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV15Index {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_escrow_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_check_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_payment_channel_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_trust_line_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ledger_index_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

impl BorshSerialize for UtxoJournal {
    fn serialize<W: borsh::io::Write>(&self, writer: &mut W) -> borsh::io::Result<()> {
        // Offer meta is the DEX trailing field. Covenant vectors stay optional on
        // decode so offer-only journals written before this merge still load.
        BorshSerialize::serialize(&self.spent, writer)?;
        BorshSerialize::serialize(&self.created, writer)?;
        BorshSerialize::serialize(&self.fees, writer)?;
        BorshSerialize::serialize(&self.subsidy, writer)?;
        BorshSerialize::serialize(&self.coinbase_total, writer)?;
        BorshSerialize::serialize(&self.account_before, writer)?;
        BorshSerialize::serialize(&self.stake_meta_before, writer)?;
        BorshSerialize::serialize(&self.payment_meta_before, writer)?;
        BorshSerialize::serialize(&self.data_availability_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_policy_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_deposit_preauth_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_regular_key_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_signer_list_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_ticket_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_escrow_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_check_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_payment_channel_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_trust_line_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_ledger_index_meta_before, writer)?;
        BorshSerialize::serialize(&self.drc_offer_meta_before, writer)?;
        BorshSerialize::serialize(&self.tlt_covenant_created, writer)?;
        BorshSerialize::serialize(&self.tlt_covenant_spent, writer)?;
        // Empty passport meta stays off the pre-passport journal wire so
        // default journals still end with the two covenant length prefixes.
        if !self.passport_meta_before.is_empty() {
            BorshSerialize::serialize(&self.passport_meta_before, writer)?;
        }
        Ok(())
    }
}

impl BorshDeserialize for UtxoJournal {
    fn deserialize_reader<R: borsh::io::Read>(reader: &mut R) -> Result<Self, borsh::io::Error> {
        let mut journal = Self {
            spent: Vec::deserialize_reader(reader)?,
            created: Vec::deserialize_reader(reader)?,
            fees: u64::deserialize_reader(reader)?,
            subsidy: u64::deserialize_reader(reader)?,
            coinbase_total: u64::deserialize_reader(reader)?,
            account_before: Vec::deserialize_reader(reader)?,
            stake_meta_before: Vec::deserialize_reader(reader)?,
            payment_meta_before: Vec::deserialize_reader(reader)?,
            data_availability_meta_before: Vec::deserialize_reader(reader)?,
            drc_policy_meta_before: Vec::deserialize_reader(reader)?,
            drc_deposit_preauth_meta_before: Vec::deserialize_reader(reader)?,
            drc_regular_key_meta_before: Vec::deserialize_reader(reader)?,
            drc_signer_list_meta_before: Vec::deserialize_reader(reader)?,
            drc_ticket_meta_before: Vec::deserialize_reader(reader)?,
            drc_escrow_meta_before: Vec::deserialize_reader(reader)?,
            drc_check_meta_before: Vec::deserialize_reader(reader)?,
            drc_payment_channel_meta_before: Vec::deserialize_reader(reader)?,
            drc_trust_line_meta_before: Vec::deserialize_reader(reader)?,
            drc_ledger_index_meta_before: Vec::deserialize_reader(reader)?,
            drc_offer_meta_before: Vec::deserialize_reader(reader)?,
            tlt_covenant_created: Vec::new(),
            tlt_covenant_spent: Vec::new(),
            passport_meta_before: Vec::new(),
        };
        if let Some(created) = read_optional_vec(reader)? {
            journal.tlt_covenant_created = created;
            journal.tlt_covenant_spent = Vec::deserialize_reader(reader)?;
            if let Some(passports) = read_optional_vec(reader)? {
                journal.passport_meta_before = passports;
            }
        }
        Ok(journal)
    }
}

fn read_optional_vec<T, R>(reader: &mut R) -> Result<Option<Vec<T>>, borsh::io::Error>
where
    T: BorshDeserialize,
    R: borsh::io::Read,
{
    let Some(len) = read_optional_len(reader)? else {
        return Ok(None);
    };
    let mut values = Vec::with_capacity((len as usize).min(1024));
    for _ in 0..len {
        values.push(T::deserialize_reader(reader)?);
    }
    Ok(Some(values))
}

fn read_optional_len<R: borsh::io::Read>(reader: &mut R) -> Result<Option<u32>, borsh::io::Error> {
    let mut bytes = [0u8; 4];
    let mut filled = 0usize;
    while filled < bytes.len() {
        match reader.read(&mut bytes[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(borsh::io::Error::new(
                    borsh::io::ErrorKind::UnexpectedEof,
                    "partial trailing journal length",
                ));
            }
            Ok(read) => filled += read,
            Err(err) if err.kind() == borsh::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(Some(u32::from_le_bytes(bytes)))
}

/// Pre-v2 journal (spent + created only) for load migration.
#[derive(Debug, Clone, BorshDeserialize)]
struct LegacyUtxoJournal {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
}

/// Pre-lane journal (UTXO accounting only).
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV2 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
}

/// Multi-lane journal before native DRC payment metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV3 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before authenticated data-commitment metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV4 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC recipient-policy metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV5 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC signer-list metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV8 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC check metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV11 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_escrow_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC escrow metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV10 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC ticket metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV9 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC regular-key metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV7 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC deposit-preauthorization metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV6 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC payment channel metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV12 {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_escrow_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_check_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Multi-lane journal before DRC trust-line / issued-transfer metadata.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV13Paychan {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_escrow_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_check_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_payment_channel_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// Schema-20 journal before the common DRC ledger-object index.
#[derive(Debug, Clone, BorshDeserialize)]
struct UtxoJournalV14Trust {
    spent: Vec<(OutPoint, TxOut)>,
    created: Vec<OutPoint>,
    fees: u64,
    subsidy: u64,
    coinbase_total: u64,
    account_before: Vec<(NativeAssetId, Address, AccountState)>,
    stake_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    payment_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    data_availability_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_policy_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_deposit_preauth_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_regular_key_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_signer_list_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_ticket_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_escrow_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_check_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_payment_channel_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    drc_trust_line_meta_before: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

impl UtxoJournal {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, StateError> {
        if let Ok(j) = Self::try_from_slice(bytes) {
            return Ok(j);
        }
        if let Ok(v15) = UtxoJournalV15Index::try_from_slice(bytes) {
            return Ok(Self {
                spent: v15.spent,
                created: v15.created,
                fees: v15.fees,
                subsidy: v15.subsidy,
                coinbase_total: v15.coinbase_total,
                account_before: v15.account_before,
                stake_meta_before: v15.stake_meta_before,
                payment_meta_before: v15.payment_meta_before,
                data_availability_meta_before: v15.data_availability_meta_before,
                drc_policy_meta_before: v15.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v15.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v15.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v15.drc_signer_list_meta_before,
                drc_ticket_meta_before: v15.drc_ticket_meta_before,
                drc_escrow_meta_before: v15.drc_escrow_meta_before,
                drc_check_meta_before: v15.drc_check_meta_before,
                drc_payment_channel_meta_before: v15.drc_payment_channel_meta_before,
                drc_trust_line_meta_before: v15.drc_trust_line_meta_before,
                drc_ledger_index_meta_before: v15.drc_ledger_index_meta_before,
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v14) = UtxoJournalV14Trust::try_from_slice(bytes) {
            return Ok(Self {
                spent: v14.spent,
                created: v14.created,
                fees: v14.fees,
                subsidy: v14.subsidy,
                coinbase_total: v14.coinbase_total,
                account_before: v14.account_before,
                stake_meta_before: v14.stake_meta_before,
                payment_meta_before: v14.payment_meta_before,
                data_availability_meta_before: v14.data_availability_meta_before,
                drc_policy_meta_before: v14.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v14.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v14.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v14.drc_signer_list_meta_before,
                drc_ticket_meta_before: v14.drc_ticket_meta_before,
                drc_escrow_meta_before: v14.drc_escrow_meta_before,
                drc_check_meta_before: v14.drc_check_meta_before,
                drc_payment_channel_meta_before: v14.drc_payment_channel_meta_before,
                drc_trust_line_meta_before: v14.drc_trust_line_meta_before,
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v13) = UtxoJournalV13Paychan::try_from_slice(bytes) {
            return Ok(Self {
                spent: v13.spent,
                created: v13.created,
                fees: v13.fees,
                subsidy: v13.subsidy,
                coinbase_total: v13.coinbase_total,
                account_before: v13.account_before,
                stake_meta_before: v13.stake_meta_before,
                payment_meta_before: v13.payment_meta_before,
                data_availability_meta_before: v13.data_availability_meta_before,
                drc_policy_meta_before: v13.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v13.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v13.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v13.drc_signer_list_meta_before,
                drc_ticket_meta_before: v13.drc_ticket_meta_before,
                drc_escrow_meta_before: v13.drc_escrow_meta_before,
                drc_check_meta_before: v13.drc_check_meta_before,
                drc_payment_channel_meta_before: v13.drc_payment_channel_meta_before,
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v12) = UtxoJournalV12::try_from_slice(bytes) {
            return Ok(Self {
                spent: v12.spent,
                created: v12.created,
                fees: v12.fees,
                subsidy: v12.subsidy,
                coinbase_total: v12.coinbase_total,
                account_before: v12.account_before,
                stake_meta_before: v12.stake_meta_before,
                payment_meta_before: v12.payment_meta_before,
                data_availability_meta_before: v12.data_availability_meta_before,
                drc_policy_meta_before: v12.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v12.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v12.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v12.drc_signer_list_meta_before,
                drc_ticket_meta_before: v12.drc_ticket_meta_before,
                drc_escrow_meta_before: v12.drc_escrow_meta_before,
                drc_check_meta_before: v12.drc_check_meta_before,
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v11) = UtxoJournalV11::try_from_slice(bytes) {
            return Ok(Self {
                spent: v11.spent,
                created: v11.created,
                fees: v11.fees,
                subsidy: v11.subsidy,
                coinbase_total: v11.coinbase_total,
                account_before: v11.account_before,
                stake_meta_before: v11.stake_meta_before,
                payment_meta_before: v11.payment_meta_before,
                data_availability_meta_before: v11.data_availability_meta_before,
                drc_policy_meta_before: v11.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v11.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v11.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v11.drc_signer_list_meta_before,
                drc_ticket_meta_before: v11.drc_ticket_meta_before,
                drc_escrow_meta_before: v11.drc_escrow_meta_before,
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v10) = UtxoJournalV10::try_from_slice(bytes) {
            return Ok(Self {
                spent: v10.spent,
                created: v10.created,
                fees: v10.fees,
                subsidy: v10.subsidy,
                coinbase_total: v10.coinbase_total,
                account_before: v10.account_before,
                stake_meta_before: v10.stake_meta_before,
                payment_meta_before: v10.payment_meta_before,
                data_availability_meta_before: v10.data_availability_meta_before,
                drc_policy_meta_before: v10.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v10.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v10.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v10.drc_signer_list_meta_before,
                drc_ticket_meta_before: v10.drc_ticket_meta_before,
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v9) = UtxoJournalV9::try_from_slice(bytes) {
            return Ok(Self {
                spent: v9.spent,
                created: v9.created,
                fees: v9.fees,
                subsidy: v9.subsidy,
                coinbase_total: v9.coinbase_total,
                account_before: v9.account_before,
                stake_meta_before: v9.stake_meta_before,
                payment_meta_before: v9.payment_meta_before,
                data_availability_meta_before: v9.data_availability_meta_before,
                drc_policy_meta_before: v9.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v9.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v9.drc_regular_key_meta_before,
                drc_signer_list_meta_before: v9.drc_signer_list_meta_before,
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v8) = UtxoJournalV8::try_from_slice(bytes) {
            return Ok(Self {
                spent: v8.spent,
                created: v8.created,
                fees: v8.fees,
                subsidy: v8.subsidy,
                coinbase_total: v8.coinbase_total,
                account_before: v8.account_before,
                stake_meta_before: v8.stake_meta_before,
                payment_meta_before: v8.payment_meta_before,
                data_availability_meta_before: v8.data_availability_meta_before,
                drc_policy_meta_before: v8.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v8.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: v8.drc_regular_key_meta_before,
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v7) = UtxoJournalV7::try_from_slice(bytes) {
            return Ok(Self {
                spent: v7.spent,
                created: v7.created,
                fees: v7.fees,
                subsidy: v7.subsidy,
                coinbase_total: v7.coinbase_total,
                account_before: v7.account_before,
                stake_meta_before: v7.stake_meta_before,
                payment_meta_before: v7.payment_meta_before,
                data_availability_meta_before: v7.data_availability_meta_before,
                drc_policy_meta_before: v7.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: v7.drc_deposit_preauth_meta_before,
                drc_regular_key_meta_before: Vec::new(),
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v6) = UtxoJournalV6::try_from_slice(bytes) {
            return Ok(Self {
                spent: v6.spent,
                created: v6.created,
                fees: v6.fees,
                subsidy: v6.subsidy,
                coinbase_total: v6.coinbase_total,
                account_before: v6.account_before,
                stake_meta_before: v6.stake_meta_before,
                payment_meta_before: v6.payment_meta_before,
                data_availability_meta_before: v6.data_availability_meta_before,
                drc_policy_meta_before: v6.drc_policy_meta_before,
                drc_deposit_preauth_meta_before: Vec::new(),
                drc_regular_key_meta_before: Vec::new(),
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v5) = UtxoJournalV5::try_from_slice(bytes) {
            return Ok(Self {
                spent: v5.spent,
                created: v5.created,
                fees: v5.fees,
                subsidy: v5.subsidy,
                coinbase_total: v5.coinbase_total,
                account_before: v5.account_before,
                stake_meta_before: v5.stake_meta_before,
                payment_meta_before: v5.payment_meta_before,
                data_availability_meta_before: v5.data_availability_meta_before,
                drc_policy_meta_before: Vec::new(),
                drc_deposit_preauth_meta_before: Vec::new(),
                drc_regular_key_meta_before: Vec::new(),
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v4) = UtxoJournalV4::try_from_slice(bytes) {
            return Ok(Self {
                spent: v4.spent,
                created: v4.created,
                fees: v4.fees,
                subsidy: v4.subsidy,
                coinbase_total: v4.coinbase_total,
                account_before: v4.account_before,
                stake_meta_before: v4.stake_meta_before,
                payment_meta_before: v4.payment_meta_before,
                data_availability_meta_before: Vec::new(),
                drc_policy_meta_before: Vec::new(),
                drc_deposit_preauth_meta_before: Vec::new(),
                drc_regular_key_meta_before: Vec::new(),
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v3) = UtxoJournalV3::try_from_slice(bytes) {
            return Ok(Self {
                spent: v3.spent,
                created: v3.created,
                fees: v3.fees,
                subsidy: v3.subsidy,
                coinbase_total: v3.coinbase_total,
                account_before: v3.account_before,
                stake_meta_before: v3.stake_meta_before,
                payment_meta_before: Vec::new(),
                data_availability_meta_before: Vec::new(),
                drc_policy_meta_before: Vec::new(),
                drc_deposit_preauth_meta_before: Vec::new(),
                drc_regular_key_meta_before: Vec::new(),
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        if let Ok(v2) = UtxoJournalV2::try_from_slice(bytes) {
            return Ok(Self {
                spent: v2.spent,
                created: v2.created,
                fees: v2.fees,
                subsidy: v2.subsidy,
                coinbase_total: v2.coinbase_total,
                account_before: Vec::new(),
                stake_meta_before: Vec::new(),
                payment_meta_before: Vec::new(),
                data_availability_meta_before: Vec::new(),
                drc_policy_meta_before: Vec::new(),
                drc_deposit_preauth_meta_before: Vec::new(),
                drc_regular_key_meta_before: Vec::new(),
                drc_signer_list_meta_before: Vec::new(),
                drc_ticket_meta_before: Vec::new(),
                drc_escrow_meta_before: Vec::new(),
                drc_check_meta_before: Vec::new(),
                drc_payment_channel_meta_before: Vec::new(),
                drc_trust_line_meta_before: Vec::new(),
                drc_ledger_index_meta_before: Vec::new(),
                drc_offer_meta_before: Vec::new(),
                tlt_covenant_created: Vec::new(),
                tlt_covenant_spent: Vec::new(),
                passport_meta_before: Vec::new(),
            });
        }
        let legacy = LegacyUtxoJournal::try_from_slice(bytes)
            .map_err(|e| StateError::Storage(e.to_string()))?;
        Ok(Self {
            spent: legacy.spent,
            created: legacy.created,
            fees: 0,
            subsidy: 0,
            coinbase_total: 0,
            account_before: Vec::new(),
            stake_meta_before: Vec::new(),
            payment_meta_before: Vec::new(),
            data_availability_meta_before: Vec::new(),
            drc_policy_meta_before: Vec::new(),
            drc_deposit_preauth_meta_before: Vec::new(),
            drc_regular_key_meta_before: Vec::new(),
            drc_signer_list_meta_before: Vec::new(),
            drc_ticket_meta_before: Vec::new(),
            drc_escrow_meta_before: Vec::new(),
            drc_check_meta_before: Vec::new(),
            drc_payment_channel_meta_before: Vec::new(),
            drc_trust_line_meta_before: Vec::new(),
            drc_ledger_index_meta_before: Vec::new(),
            drc_offer_meta_before: Vec::new(),
            tlt_covenant_created: Vec::new(),
            tlt_covenant_spent: Vec::new(),
            passport_meta_before: Vec::new(),
        })
    }
}

/// Implicit fee of a transfer (`input − output`) against the live UTXO set.
pub fn transfer_fee(store: &StateStore, tx: &Transaction) -> Result<u64, StateError> {
    if tx.inputs.is_empty() {
        return Ok(0);
    }
    let mut input_value = 0u64;
    for input in &tx.inputs {
        let out = load_utxo(store, &input.previous_outpoint)?;
        input_value = input_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("input value overflow".into()))?;
    }
    let mut output_value = 0u64;
    for out in &tx.outputs {
        output_value = output_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("output value overflow".into()))?;
    }
    if input_value < output_value {
        return Err(StateError::InvalidTx(format!(
            "insufficient funds: in={input_value} out={output_value}"
        )));
    }
    Ok(input_value - output_value)
}

/// Sum of transfer fees in `txs` (coinbase-shaped entries contribute 0).
///
/// Package-aware: an input that spends an output created by an **earlier** transaction in
/// the same `txs` list is valued from that in-block output, so parent→child transaction
/// packages are priced consistently with [`apply_block`] (which spends same-block outputs
/// via `created_in_block`). Falls back to the live UTXO set for pre-existing inputs.
pub fn sum_transfer_fees(store: &StateStore, txs: &[Transaction]) -> Result<u64, StateError> {
    let mut total = 0u64;
    let mut created: HashMap<OutPoint, TxOut> = HashMap::new();
    for tx in txs {
        if !tx.inputs.is_empty() {
            total = total
                .checked_add(transfer_fee_in_context(store, tx, &created)?)
                .ok_or_else(|| StateError::InvalidTx("fee overflow".into()))?;
        }
        let tx_id = tx.tx_id();
        for (index, out) in tx.outputs.iter().enumerate() {
            created.insert(
                OutPoint {
                    tx_id,
                    index: index as u32,
                },
                out.clone(),
            );
        }
    }
    Ok(total)
}

/// Implicit fee of a transfer, resolving inputs against `created` (same-block outputs)
/// first, then the live UTXO set.
fn transfer_fee_in_context(
    store: &StateStore,
    tx: &Transaction,
    created: &HashMap<OutPoint, TxOut>,
) -> Result<u64, StateError> {
    if tx.inputs.is_empty() {
        return Ok(0);
    }
    let mut input_value = 0u64;
    for input in &tx.inputs {
        let out = match created.get(&input.previous_outpoint) {
            Some(out) => out.clone(),
            None => load_utxo(store, &input.previous_outpoint)?,
        };
        input_value = input_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("input value overflow".into()))?;
    }
    let mut output_value = 0u64;
    for out in &tx.outputs {
        output_value = output_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("output value overflow".into()))?;
    }
    if input_value < output_value {
        return Err(StateError::InvalidTx(format!(
            "insufficient funds: in={input_value} out={output_value}"
        )));
    }
    Ok(input_value - output_value)
}

/// Apply all transactions in `block` to `cf_utxo`.
///
/// Rules:
/// - **Exactly one** coinbase (`inputs` empty); its outputs must total
///   ≤ `emission_reward + Σ transfer fees`
/// - Non-coinbase txs must verify secp256k1 auth; each spent UTXO must belong to the signer
/// - Input value ≥ output value (difference is the fee paid to the coinbase miner)
/// - No double-spends within the block or against the live set
/// - Newly created outpoints must not already exist (duplicate coinbase bodies rejected)
pub fn apply_block(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
) -> Result<UtxoJournal, StateError> {
    apply_block_with_auth(store, block, emission_reward, None)
}

/// Like [`apply_block`] with optional network-bound signature verification.
pub fn apply_block_with_auth(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
    auth: Option<&TxAuthContext>,
) -> Result<UtxoJournal, StateError> {
    let result = apply_block_batched_with_auth(store, block, emission_reward, auth)?;
    store.write_batch(result.batch)?;
    Ok(result.journal)
}

/// Compute a block's UTXO transition without mutating the store.
///
/// Returns journal, typed acceptance outcomes, and an uncommitted [`WriteBatch`].
/// Callers can extend the batch (journal record, acceptance, issued-supply) and
/// commit atomically via [`StateStore::write_batch`].
pub fn apply_block_batched(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
) -> Result<BlockApplyResult, StateError> {
    apply_block_batched_with_auth(store, block, emission_reward, None)
}

/// How to treat duplicate / conflicting transactions when applying a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// Any double-spend or duplicate outpoint fails the block (mempool / lone validation).
    Strict,
    /// Skip txs whose inputs are already spent (or outputs already exist).
    ///
    /// Used when applying blues in virtual order so ordinary concurrent mempool
    /// duplicates and conflicting sibling spends do not invalidate a merge block.
    /// Consensus order determines the winner: first applied blue wins the UTXO.
    Virtual,
}

/// Like [`apply_block_batched`] with optional network-bound signature verification.
pub fn apply_block_batched_with_auth(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
    auth: Option<&TxAuthContext>,
) -> Result<BlockApplyResult, StateError> {
    apply_block_batched_mode(store, block, emission_reward, auth, None, ApplyMode::Strict)
}

/// Strict block apply with the containing block's validated GHOSTDAG blue score.
pub fn apply_block_batched_with_auth_at_blue_score(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
    auth: Option<&TxAuthContext>,
    application_blue_score: u64,
) -> Result<BlockApplyResult, StateError> {
    apply_block_batched_mode(
        store,
        block,
        emission_reward,
        auth,
        Some(application_blue_score),
        ApplyMode::Strict,
    )
}

/// Virtual-order apply: skip already-spent / duplicate-outpoint txs instead of failing.
///
/// Emits a [`BlockAcceptanceRecord`]: only [`TransactionAcceptance::Accepted`] txs
/// mutate UTXO and credit fees. Soft-skipped conflicts become `ConflictLost` or
/// `ExactDuplicate` after full structural/auth validation.
pub fn apply_block_batched_virtual(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
    auth: Option<&TxAuthContext>,
) -> Result<BlockApplyResult, StateError> {
    apply_block_batched_mode(
        store,
        block,
        emission_reward,
        auth,
        None,
        ApplyMode::Virtual,
    )
}

/// Virtual-order apply with the containing block's validated GHOSTDAG blue score.
pub fn apply_block_batched_virtual_at_blue_score(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
    auth: Option<&TxAuthContext>,
    application_blue_score: u64,
) -> Result<BlockApplyResult, StateError> {
    apply_block_batched_mode(
        store,
        block,
        emission_reward,
        auth,
        Some(application_blue_score),
        ApplyMode::Virtual,
    )
}

fn apply_block_batched_mode(
    store: &StateStore,
    block: &Block,
    emission_reward: u64,
    auth: Option<&TxAuthContext>,
    application_blue_score: Option<u64>,
    mode: ApplyMode,
) -> Result<BlockApplyResult, StateError> {
    let mut batch = WriteBatch::new();
    let mut journal = UtxoJournal::default();
    let mut spent_in_block: HashSet<OutPoint> = HashSet::new();
    let mut created_in_block: HashMap<OutPoint, TxOut> = HashMap::new();
    let mut coinbase_created: HashSet<OutPoint> = HashSet::new();
    let mut coinbases = 0u32;
    let mut coinbase_total = 0u64;
    let mut applied_fees = 0u64;
    let mut statuses: Vec<TransactionAcceptance> = Vec::with_capacity(block.transactions.len());
    let mut accepted_tx_ids: HashSet<Hash> = HashSet::new();

    // Pre-scan transfers that will apply so coinbase budget matches Virtual skips.
    let transferable = selectable_transfers(store, block, auth, mode)?;
    for (_, fee) in &transferable {
        applied_fees = applied_fees
            .checked_add(*fee)
            .ok_or_else(|| StateError::InvalidTx("fee overflow".into()))?;
    }
    let covenant_blue_score = application_blue_score.unwrap_or(0);
    let covenant_median_time = crate::tlt_covenant::block_median_time_secs(store, block)?;
    let skip_existing_coinbase = if mode == ApplyMode::Virtual {
        let mut skip = false;
        for tx in &block.transactions {
            if tx.inputs.is_empty() && coinbase_outpoints_exist(store, tx)? {
                skip = true;
            }
        }
        skip
    } else {
        false
    };
    let (predicted_addresses, predicted_coinbase, v1_spent) =
        crate::tlt_covenant::predicted_address_outputs(
            block,
            &transferable,
            skip_existing_coinbase,
        );
    let (covenant_indexes, covenant_fees) = crate::tlt_covenant::selectable_covenant_fees(
        store,
        block,
        auth,
        covenant_blue_score,
        covenant_median_time,
        mode,
        &predicted_addresses,
        &v1_spent,
        &predicted_coinbase,
    )?;
    applied_fees = applied_fees
        .checked_add(covenant_fees)
        .ok_or_else(|| StateError::InvalidTx("fee overflow".into()))?;
    let coinbase_budget = emission_reward
        .checked_add(applied_fees)
        .ok_or_else(|| StateError::Coinbase("reward overflow".into()))?;

    let mut transfer_idx = 0usize;
    for tx in &block.transactions {
        if tx.inputs.is_empty() {
            coinbases += 1;
            if coinbases > 1 {
                return Err(StateError::Coinbase("multiple coinbase txs".into()));
            }
            if mode == ApplyMode::Virtual && coinbase_outpoints_exist(store, tx)? {
                // Identical sibling coinbase already created — skip (subsidy 0).
                statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            coinbase_total = apply_coinbase(
                store,
                tx,
                coinbase_budget,
                &mut batch,
                &mut journal,
                &mut created_in_block,
                &mut coinbase_created,
            )?;
            accepted_tx_ids.insert(tx.tx_id());
            statuses.push(TransactionAcceptance::Accepted);
        } else if transfer_idx < transferable.len()
            && transferable[transfer_idx].0.tx_id() == tx.tx_id()
        {
            apply_transfer(
                store,
                tx,
                auth,
                &mut batch,
                &mut journal,
                &mut spent_in_block,
                &mut created_in_block,
                &coinbase_created,
            )?;
            accepted_tx_ids.insert(tx.tx_id());
            statuses.push(TransactionAcceptance::Accepted);
            transfer_idx += 1;
        } else if mode == ApplyMode::Virtual {
            // Skipped duplicate / conflicting transfer — still fully validate auth
            // so garbage cannot hide in blue blocks unnoticed. Auth failure fails
            // the block (not a soft status): Invalid must not be silently dropped.
            let _ = verify_and_signer(tx, auth)?;
            if accepted_tx_ids.contains(&tx.tx_id()) {
                statuses.push(TransactionAcceptance::ExactDuplicate);
            } else {
                statuses.push(TransactionAcceptance::ConflictLost);
            }
        } else {
            apply_transfer(
                store,
                tx,
                auth,
                &mut batch,
                &mut journal,
                &mut spent_in_block,
                &mut created_in_block,
                &coinbase_created,
            )?;
            accepted_tx_ids.insert(tx.tx_id());
            statuses.push(TransactionAcceptance::Accepted);
        }
    }
    if coinbases == 0 {
        return Err(StateError::Coinbase("missing coinbase".into()));
    }

    crate::tlt_covenant::apply_covenant_indexes(
        store,
        block,
        &covenant_indexes,
        auth,
        covenant_blue_score,
        covenant_median_time,
        &mut batch,
        &mut journal,
        &mut spent_in_block,
        &mut created_in_block,
        &coinbase_created,
    )?;

    journal.fees = applied_fees;
    journal.coinbase_total = coinbase_total;
    journal.subsidy = coinbase_total.saturating_sub(applied_fees.min(coinbase_total));

    // Fees credit only Accepted transfers (selectable set).
    debug_assert_eq!(
        statuses
            .iter()
            .filter(|s| s.credits_fees() && !matches!(s, TransactionAcceptance::Accepted))
            .count(),
        0
    );

    let (
        drc_ticket_create_statuses,
        drc_escrow_create_statuses,
        drc_escrow_finish_statuses,
        drc_escrow_cancel_statuses,
        drc_check_create_statuses,
        drc_check_cash_statuses,
        drc_check_cancel_statuses,
        drc_payment_channel_create_statuses,
        drc_payment_channel_fund_statuses,
        drc_payment_channel_claim_statuses,
        drc_payment_channel_close_statuses,
        drc_trust_line_set_statuses,
        drc_issued_transfer_statuses,
        drc_issued_asset_policy_set_statuses,
        drc_trust_line_issuer_control_statuses,
        drc_issued_clawback_statuses,
        drc_offer_create_statuses,
        drc_offer_cancel_statuses,
        account_statuses,
        execution_statuses,
        stake_statuses,
        drc_regular_key_statuses,
        drc_signer_list_statuses,
        drc_policy_statuses,
        drc_deposit_preauth_statuses,
        payment_statuses,
        data_commitment_statuses,
    ) = apply_trident_lanes(
        store,
        block,
        auth,
        application_blue_score,
        mode,
        &mut batch,
        &mut journal,
        &mut spent_in_block,
        &mut created_in_block,
    )?;

    let acceptance = BlockAcceptanceRecord {
        block_hash: block.id(),
        statuses,
        account_statuses,
        stake_statuses,
        execution_statuses,
        payment_statuses,
        data_commitment_statuses,
        drc_regular_key_statuses,
        drc_signer_list_statuses,
        drc_ticket_create_statuses,
        drc_escrow_create_statuses,
        drc_escrow_finish_statuses,
        drc_escrow_cancel_statuses,
        drc_check_create_statuses,
        drc_check_cash_statuses,
        drc_check_cancel_statuses,
        drc_payment_channel_create_statuses,
        drc_payment_channel_fund_statuses,
        drc_payment_channel_claim_statuses,
        drc_payment_channel_close_statuses,
        drc_trust_line_set_statuses,
        drc_issued_transfer_statuses,
        drc_issued_asset_policy_set_statuses,
        drc_trust_line_issuer_control_statuses,
        drc_issued_clawback_statuses,
        drc_offer_create_statuses,
        drc_offer_cancel_statuses,
        drc_policy_statuses,
        drc_deposit_preauth_statuses,
    };
    crate::drc_ledger_object::index_accepted_drc_operations_with_auth_into(
        store,
        block,
        &acceptance,
        application_blue_score,
        auth,
        &mut batch,
        &mut journal,
    )?;

    Ok(BlockApplyResult {
        journal,
        acceptance,
        batch,
    })
}

/// Soft-skippable lane conflicts under [`ApplyMode::Virtual`] (auth failures are hard).
fn is_lane_soft_conflict(err: &StateError) -> bool {
    match err {
        StateError::InvalidTx(msg) => {
            msg.contains("bad nonce")
                || msg.contains("bad stake nonce")
                || msg.contains("insufficient account balance")
                || msg.contains("insufficient liquid stake funds")
                || msg.contains("unknown validator")
                || msg.contains("already bonded")
                || msg.contains("self-transfer forbidden")
                || msg.contains("bad OVL execution nonce")
                || msg.contains("insufficient OVL execution balance")
                || msg.contains("bad DRC payment nonce")
                || msg.contains("insufficient DRC payment balance")
                || msg.contains("duplicate DRC payment id")
                || msg.contains("duplicate DRC merchant invoice")
                || msg.contains("bad DRC account-policy nonce")
                || msg.contains("insufficient DRC account-policy balance")
                || msg.contains("DRC destination tag required")
                || msg.contains("bad DRC deposit-preauthorization nonce")
                || msg.contains("insufficient DRC deposit-preauthorization balance")
                || msg.contains("duplicate DRC deposit preauthorization")
                || msg.contains("missing DRC deposit preauthorization")
                || msg.contains("DRC deposit authorization required")
                || msg.contains("bad DRC account nonce")
                || msg.contains("unknown DRC ticket sequence")
                || msg.contains("bad DRC ticket-create nonce")
                || msg.contains("duplicate DRC ticket sequence")
                || msg.contains("DRC outstanding ticket cap exceeded")
                || msg.contains("duplicate DRC escrow id")
                || msg.contains("unknown DRC escrow")
                || msg.contains("DRC escrow already settled")
                || msg.contains("DRC live escrow cap exceeded")
                || msg.contains("bad DRC escrow-create nonce")
                || msg.contains("insufficient DRC escrow-create balance")
                || msg.contains("bad DRC escrow-finish nonce")
                || msg.contains("insufficient DRC escrow-finish balance")
                || msg.contains("bad DRC escrow-cancel nonce")
                || msg.contains("insufficient DRC escrow-cancel balance")
                || msg.contains("DRC escrow finish not yet allowed")
                || msg.contains("DRC escrow cancel not yet allowed")
                || msg.contains("duplicate DRC check id")
                || msg.contains("unknown DRC check")
                || msg.contains("DRC check already settled")
                || msg.contains("DRC live check cap exceeded")
                || msg.contains("bad DRC check-create nonce")
                || msg.contains("insufficient DRC check-create balance")
                || msg.contains("bad DRC check-cash nonce")
                || msg.contains("insufficient DRC check-cash submitter balance")
                || msg.contains("insufficient DRC check owner balance")
                || msg.contains("bad DRC check-cancel nonce")
                || msg.contains("insufficient DRC check-cancel balance")
                || msg.contains("DRC check expired")
                || msg.contains("DRC check cash submitter must be destination")
                || msg.contains("DRC check cancel submitter not authorized")
                || msg.contains("bad trust line set nonce")
                || msg.contains("bad issued transfer nonce")
                || msg.contains("trust line delete requires zero balance")
                || msg.contains("recipient missing trust line")
                || msg.contains("sender missing trust line")
                || msg.contains("issue exceeds line limit")
                || msg.contains("transfer exceeds sender balance")
                || msg.contains("transfer exceeds recipient limit")
                || msg.contains("redeem exceeds balance")
                || msg.contains("insufficient DRC for fee")
                || msg.contains("recipient requires destination tag")
                || msg.contains("require_auth only at zero liability")
                || msg.contains("clawback only at zero liability")
                || msg.contains("no_freeze incompatible with line freeze")
                || msg.contains("clawback not enabled")
                || msg.contains("issued movement frozen")
                || msg.contains("trust line not authorized")
                || msg.contains("duplicate DRC offer id")
                || msg.contains("bad DRC offer-create nonce")
                || msg.contains("bad DRC offer-cancel nonce")
                || msg.contains("DRC offer owner is unfunded")
                || msg.contains("DRC offer fill-or-kill")
                || msg.contains("DRC offer cancel submitter is not the owner")
                || msg.contains("DRC offer match cap exceeded")
                || msg.contains("insufficient DRC offer balance")
                || msg.contains("DRC offer book cap exceeded")
                || msg.contains("DRC live offer cap exceeded")
                || msg.contains("issued balance is reserved by a DRC offer")
                || msg.contains("DRC offer expiration is already past")
        }
        _ => false,
    }
}

fn params_for_stake_asset(asset: NativeAssetId) -> Result<StakingParams, StateError> {
    match asset {
        NativeAssetId::OVL => Ok(StakingParams::ovl_default()),
        NativeAssetId::DRC => Ok(StakingParams::drc_default()),
        NativeAssetId::TLT => Err(StateError::InvalidTx("TLT cannot be staked".into())),
    }
}

fn apply_accepted_account_fee(
    store: &StateStore,
    batch: &mut WriteBatch,
    journal: &mut UtxoJournal,
    asset: NativeAssetId,
    fee: u64,
) -> Result<(), StateError> {
    if asset == NativeAssetId::DRC && fee == 0 {
        return burn_drc_fee_into(store, batch, 0);
    }
    if fee == 0 {
        return Ok(());
    }
    let key = match asset {
        NativeAssetId::DRC => burned_supply_key(NativeAssetId::DRC),
        NativeAssetId::OVL => reward_pool_meta_key(NativeAssetId::OVL),
        NativeAssetId::TLT => {
            return Err(StateError::InvalidTx(
                "TLT fees are settled by the UTXO/coinbase lane".into(),
            ));
        }
    };
    journal
        .stake_meta_before
        .extend(snapshot_meta_keys(store, &[key])?);
    match asset {
        NativeAssetId::DRC => burn_drc_fee_into(store, batch, fee),
        NativeAssetId::OVL => {
            credit_fee_share_to_reward_pool(store, batch, NativeAssetId::OVL, fee).map(|_| ())
        }
        NativeAssetId::TLT => unreachable!("TLT returned before mutation"),
    }
}

#[allow(clippy::type_complexity)]
type TridentLaneAcceptances = (
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
    Vec<TransactionAcceptance>,
);

/// Apply canonical Trident lanes and settle fees only for Accepted operations.
#[allow(clippy::too_many_arguments)]
fn apply_trident_lanes(
    store: &StateStore,
    block: &Block,
    auth: Option<&TxAuthContext>,
    application_blue_score: Option<u64>,
    mode: ApplyMode,
    batch: &mut WriteBatch,
    journal: &mut UtxoJournal,
    spent_in_block: &mut HashSet<OutPoint>,
    created_in_block: &mut HashMap<OutPoint, TxOut>,
) -> Result<TridentLaneAcceptances, StateError> {
    // Validate the detached lane even when no typed operation is present. This
    // prevents orphan or cross-kind authorization bytes from becoming inert,
    // consensus-accepted block data.
    let working_block = if let Some(ctx) = auth {
        agora_types::validate_drc_multisign_attachment_lane(block, &ctx.chain_id, &ctx.genesis)
            .map_err(|e| StateError::InvalidTx(e.to_string()))?;
        if block.drc_multisign_attachments.is_empty() {
            Cow::Borrowed(block)
        } else {
            agora_types::merge_drc_multisign_attachments(block.clone(), &ctx.chain_id, &ctx.genesis)
                .map(Cow::Owned)
                .map_err(|e| StateError::InvalidTx(e.to_string()))?
        }
    } else {
        if !block.drc_multisign_attachments.is_empty() {
            return Err(StateError::InvalidTx(
                "DRC multisign attachment lane requires network-bound auth".into(),
            ));
        }
        Cow::Borrowed(block)
    };
    let block = working_block.as_ref();

    if block.drc_ticket_creates.is_empty()
        && block.drc_escrow_creates.is_empty()
        && block.drc_escrow_finishes.is_empty()
        && block.drc_escrow_cancels.is_empty()
        && block.drc_check_creates.is_empty()
        && block.drc_check_cashes.is_empty()
        && block.drc_check_cancels.is_empty()
        && block.drc_payment_channel_creates.is_empty()
        && block.drc_payment_channel_funds.is_empty()
        && block.drc_payment_channel_claims.is_empty()
        && block.drc_payment_channel_closes.is_empty()
        && block.drc_trust_line_sets.is_empty()
        && block.drc_issued_transfers.is_empty()
        && block.drc_issued_asset_policy_sets.is_empty()
        && block.drc_trust_line_issuer_controls.is_empty()
        && block.drc_issued_clawbacks.is_empty()
        && block.drc_offer_creates.is_empty()
        && block.drc_offer_cancels.is_empty()
        && block.account_transfers.is_empty()
        && block.ovl_executions.is_empty()
        && block.drc_payments.is_empty()
        && block.data_commitments.is_empty()
        && block.drc_account_policies.is_empty()
        && block.drc_deposit_preauths.is_empty()
        && block.drc_regular_keys.is_empty()
        && block.drc_signer_lists.is_empty()
        && block.stake_ops.is_empty()
        && block.passport_attestations.is_empty()
        && block.hub_registrations.is_empty()
        && block.grant_registrations.is_empty()
        && block.mission_registrations.is_empty()
        && block.treasury_disbursements.is_empty()
        && block.vesting_unlocks.is_empty()
        && block.civic_proposals.is_empty()
        && block.civic_votes.is_empty()
    {
        return Ok((
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ));
    }
    if (!block.drc_ticket_creates.is_empty()
        || !block.drc_escrow_creates.is_empty()
        || !block.drc_escrow_finishes.is_empty()
        || !block.drc_escrow_cancels.is_empty()
        || !block.drc_check_creates.is_empty()
        || !block.drc_check_cashes.is_empty()
        || !block.drc_check_cancels.is_empty()
        || !block.drc_payment_channel_creates.is_empty()
        || !block.drc_payment_channel_funds.is_empty()
        || !block.drc_payment_channel_claims.is_empty()
        || !block.drc_payment_channel_closes.is_empty()
        || !block.drc_trust_line_sets.is_empty()
        || !block.drc_issued_transfers.is_empty()
        || !block.drc_issued_asset_policy_sets.is_empty()
        || !block.drc_trust_line_issuer_controls.is_empty()
        || !block.drc_issued_clawbacks.is_empty()
        || !block.drc_offer_creates.is_empty()
        || !block.drc_offer_cancels.is_empty()
        || !block.stake_ops.is_empty()
        || !block.ovl_executions.is_empty()
        || !block.drc_payments.is_empty()
        || !block.drc_account_policies.is_empty()
        || !block.drc_deposit_preauths.is_empty()
        || !block.drc_regular_keys.is_empty()
        || !block.drc_signer_lists.is_empty())
        && auth.is_none()
    {
        return Err(StateError::InvalidTx(
            "stake/execution/payment/policy/preauthorization/regular-key/signer-list/escrow/check/payment-channel/trust-line/issued-control/offer ops require network-bound auth"
                .into(),
        ));
    }
    if !block.data_commitments.is_empty() && auth.is_none() {
        return Err(StateError::InvalidTx(
            "data commitments require network-bound auth".into(),
        ));
    }
    if !block.passport_attestations.is_empty() && auth.is_none() {
        return Err(StateError::InvalidTx(
            "passport attestations require network-bound auth".into(),
        ));
    }
    if (!block.hub_registrations.is_empty()
        || !block.grant_registrations.is_empty()
        || !block.mission_registrations.is_empty())
        && auth.is_none()
    {
        return Err(StateError::InvalidTx(
            "hub/grant/mission registrations require network-bound auth".into(),
        ));
    }
    if !block.treasury_disbursements.is_empty() && auth.is_none() {
        return Err(StateError::InvalidTx(
            "treasury disbursements require network-bound auth".into(),
        ));
    }
    if !block.vesting_unlocks.is_empty() && auth.is_none() {
        return Err(StateError::InvalidTx(
            "vesting unlocks require network-bound auth".into(),
        ));
    }
    if (!block.civic_proposals.is_empty() || !block.civic_votes.is_empty()) && auth.is_none() {
        return Err(StateError::InvalidTx(
            "civic proposals/votes require network-bound auth".into(),
        ));
    }
    if block.data_commitments.len() > agora_consensus::MAX_DATA_COMMITMENTS_PER_BLOCK {
        return Err(StateError::BlockLimit(format!(
            "too many data commitments: {} > {}",
            block.data_commitments.len(),
            agora_consensus::MAX_DATA_COMMITMENTS_PER_BLOCK
        )));
    }

    // Sequential visibility without committing the consensus batch early.
    let lane = store.cow_overlay();
    let mut drc_ticket_create_statuses = Vec::with_capacity(block.drc_ticket_creates.len());
    let mut drc_escrow_create_statuses = Vec::with_capacity(block.drc_escrow_creates.len());
    let mut drc_escrow_finish_statuses = Vec::with_capacity(block.drc_escrow_finishes.len());
    let mut drc_escrow_cancel_statuses = Vec::with_capacity(block.drc_escrow_cancels.len());
    let mut account_statuses = Vec::with_capacity(block.account_transfers.len());
    let mut execution_statuses = Vec::with_capacity(block.ovl_executions.len());
    let mut stake_statuses = Vec::with_capacity(block.stake_ops.len());
    let mut drc_regular_key_statuses = Vec::with_capacity(block.drc_regular_keys.len());
    let mut drc_signer_list_statuses = Vec::with_capacity(block.drc_signer_lists.len());
    let mut drc_policy_statuses = Vec::with_capacity(block.drc_account_policies.len());
    let mut drc_deposit_preauth_statuses = Vec::with_capacity(block.drc_deposit_preauths.len());
    let mut payment_statuses = Vec::with_capacity(block.drc_payments.len());
    let mut data_commitment_statuses = Vec::with_capacity(block.data_commitments.len());
    let mut seen_account_ids: HashSet<Hash> = HashSet::new();
    let mut seen_stake_ids: HashSet<Hash> = HashSet::new();
    let mut seen_execution_ids: HashSet<Hash> = HashSet::new();
    let mut seen_regular_key_ids: HashSet<Hash> = HashSet::new();
    let mut seen_signer_list_ids: HashSet<Hash> = HashSet::new();
    let mut seen_policy_ids: HashSet<Hash> = HashSet::new();
    let mut seen_deposit_preauth_ids: HashSet<Hash> = HashSet::new();
    let mut seen_payment_ids: HashSet<Hash> = HashSet::new();
    let mut seen_ticket_create_ids: HashSet<Hash> = HashSet::new();
    let mut seen_escrow_create_ids: HashSet<Hash> = HashSet::new();
    let mut seen_escrow_finish_ids: HashSet<Hash> = HashSet::new();
    let mut seen_escrow_cancel_ids: HashSet<Hash> = HashSet::new();
    let mut settled_escrow_ids: HashSet<Hash> = HashSet::new();
    let mut drc_check_create_statuses = Vec::with_capacity(block.drc_check_creates.len());
    let mut drc_check_cash_statuses = Vec::with_capacity(block.drc_check_cashes.len());
    let mut drc_check_cancel_statuses = Vec::with_capacity(block.drc_check_cancels.len());
    let mut drc_payment_channel_create_statuses =
        Vec::with_capacity(block.drc_payment_channel_creates.len());
    let mut drc_payment_channel_fund_statuses =
        Vec::with_capacity(block.drc_payment_channel_funds.len());
    let mut drc_payment_channel_claim_statuses =
        Vec::with_capacity(block.drc_payment_channel_claims.len());
    let mut drc_payment_channel_close_statuses =
        Vec::with_capacity(block.drc_payment_channel_closes.len());
    let mut seen_payment_channel_create_ids: HashSet<Hash> = HashSet::new();
    let mut seen_payment_channel_fund_ids: HashSet<Hash> = HashSet::new();
    let mut seen_payment_channel_claim_ids: HashSet<Hash> = HashSet::new();
    let mut seen_payment_channel_close_ids: HashSet<Hash> = HashSet::new();
    let mut settled_payment_channel_ids: HashSet<Hash> = HashSet::new();
    let mut seen_check_create_ids: HashSet<Hash> = HashSet::new();
    let mut seen_check_cash_ids: HashSet<Hash> = HashSet::new();
    let mut seen_check_cancel_ids: HashSet<Hash> = HashSet::new();
    let mut settled_check_ids: HashSet<Hash> = HashSet::new();
    let mut drc_trust_line_set_statuses = Vec::with_capacity(block.drc_trust_line_sets.len());
    let mut drc_issued_transfer_statuses = Vec::with_capacity(block.drc_issued_transfers.len());
    let mut drc_issued_asset_policy_set_statuses =
        Vec::with_capacity(block.drc_issued_asset_policy_sets.len());
    let mut drc_trust_line_issuer_control_statuses =
        Vec::with_capacity(block.drc_trust_line_issuer_controls.len());
    let mut drc_issued_clawback_statuses = Vec::with_capacity(block.drc_issued_clawbacks.len());
    let mut drc_offer_create_statuses = Vec::with_capacity(block.drc_offer_creates.len());
    let mut drc_offer_cancel_statuses = Vec::with_capacity(block.drc_offer_cancels.len());
    let mut seen_trust_line_set_ids: HashSet<Hash> = HashSet::new();
    let mut seen_issued_transfer_ids: HashSet<Hash> = HashSet::new();
    let mut seen_issued_policy_set_ids: HashSet<Hash> = HashSet::new();
    let mut seen_issuer_control_ids: HashSet<Hash> = HashSet::new();
    let mut seen_issued_clawback_ids: HashSet<Hash> = HashSet::new();
    let mut seen_offer_create_ids: HashSet<Hash> = HashSet::new();
    let mut seen_offer_cancel_ids: HashSet<Hash> = HashSet::new();
    let mut deleted_trust_line_assets: HashSet<(Address, Hash)> = HashSet::new();

    // Ticket creates observe pre-block key/list/policy auth state; minted tickets are
    // visible to every later lane in this block via the copy-on-write overlay.
    for tx in &block.drc_ticket_creates {
        let id = tx.ticket_create_tx_id();
        let ctx = auth.expect("DRC ticket-create auth checked above");
        let meta_before = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_drc_ticket_create(&lane, tx, ctx, &mut op_batch, &mut acct_journal) {
            Ok(_) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::DRC,
                    tx.fee.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.drc_ticket_meta_before.extend(meta_before);
                seen_ticket_create_ids.insert(id);
                drc_ticket_create_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_ticket_create_ids.contains(&id) {
                    drc_ticket_create_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    drc_ticket_create_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    let escrow_blue_score = if !block.drc_escrow_creates.is_empty()
        || !block.drc_escrow_finishes.is_empty()
        || !block.drc_escrow_cancels.is_empty()
    {
        Some(application_blue_score.ok_or_else(|| {
            StateError::InvalidTx(
                "DRC escrow operations require a consensus application blue score".into(),
            )
        })?)
    } else {
        None
    };

    if let Some(escrow_blue_score) = escrow_blue_score {
        for tx in &block.drc_escrow_creates {
            let id = tx.escrow_id();
            let ctx = auth.expect("DRC escrow auth checked above");
            let meta_before = snapshot_meta_keys(&lane, &escrow_meta_keys_for_create(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_escrow_create(
                &lane,
                tx,
                ctx,
                escrow_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_escrow_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_escrow_create_ids.insert(id);
                    drc_escrow_create_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_escrow_create_ids.contains(&id) {
                        drc_escrow_create_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_escrow_create_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_escrow_finishes {
            let id = tx.finish_tx_id();
            if settled_escrow_ids.contains(&tx.escrow_id) {
                drc_escrow_finish_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC escrow auth checked above");
            let live = load_drc_escrow_live(&lane, &tx.escrow_id)?;
            let meta_before = if let Some(ref live) = live {
                snapshot_meta_keys(
                    &lane,
                    &escrow_meta_keys_for_settlement(&live.escrow_id, &live.owner),
                )?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_escrow_finish(
                &lane,
                tx,
                ctx,
                escrow_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_escrow_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_escrow_finish_ids.insert(id);
                    settled_escrow_ids.insert(tx.escrow_id);
                    drc_escrow_finish_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_escrow_finish_ids.contains(&id)
                        || settled_escrow_ids.contains(&tx.escrow_id)
                    {
                        drc_escrow_finish_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_escrow_finish_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_escrow_cancels {
            let id = tx.cancel_tx_id();
            if settled_escrow_ids.contains(&tx.escrow_id) {
                drc_escrow_cancel_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC escrow auth checked above");
            let live = load_drc_escrow_live(&lane, &tx.escrow_id)?;
            let meta_before = if let Some(ref live) = live {
                snapshot_meta_keys(
                    &lane,
                    &escrow_meta_keys_for_settlement(&live.escrow_id, &live.owner),
                )?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_escrow_cancel(
                &lane,
                tx,
                ctx,
                escrow_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_escrow_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_escrow_cancel_ids.insert(id);
                    settled_escrow_ids.insert(tx.escrow_id);
                    drc_escrow_cancel_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_escrow_cancel_ids.contains(&id)
                        || settled_escrow_ids.contains(&tx.escrow_id)
                    {
                        drc_escrow_cancel_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_escrow_cancel_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    let check_blue_score = if !block.drc_check_creates.is_empty()
        || !block.drc_check_cashes.is_empty()
        || !block.drc_check_cancels.is_empty()
    {
        Some(application_blue_score.ok_or_else(|| {
            StateError::InvalidTx(
                "DRC check operations require a consensus application blue score".into(),
            )
        })?)
    } else {
        None
    };

    if let Some(check_blue_score) = check_blue_score {
        for tx in &block.drc_check_creates {
            let id = tx.check_id();
            let ctx = auth.expect("DRC check auth checked above");
            let meta_before = snapshot_meta_keys(&lane, &check_meta_keys_for_create(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_check_create(
                &lane,
                tx,
                ctx,
                check_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_check_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_check_create_ids.insert(id);
                    drc_check_create_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_check_create_ids.contains(&id) {
                        drc_check_create_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_check_create_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_check_cashes {
            let id = tx.cash_tx_id();
            if settled_check_ids.contains(&tx.check_id) {
                drc_check_cash_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC check auth checked above");
            let live = load_drc_check_live(&lane, &tx.check_id)?;
            let meta_before = if let Some(ref live) = live {
                snapshot_meta_keys(
                    &lane,
                    &check_meta_keys_for_settlement(&live.check_id, &live.owner),
                )?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_check_cash(
                &lane,
                tx,
                ctx,
                check_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_check_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_check_cash_ids.insert(id);
                    settled_check_ids.insert(tx.check_id);
                    drc_check_cash_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_check_cash_ids.contains(&id) || settled_check_ids.contains(&tx.check_id)
                    {
                        drc_check_cash_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_check_cash_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_check_cancels {
            let id = tx.cancel_tx_id();
            if settled_check_ids.contains(&tx.check_id) {
                drc_check_cancel_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC check auth checked above");
            let live = load_drc_check_live(&lane, &tx.check_id)?;
            let meta_before = if let Some(ref live) = live {
                snapshot_meta_keys(
                    &lane,
                    &check_meta_keys_for_settlement(&live.check_id, &live.owner),
                )?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_check_cancel(
                &lane,
                tx,
                ctx,
                check_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_check_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_check_cancel_ids.insert(id);
                    settled_check_ids.insert(tx.check_id);
                    drc_check_cancel_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_check_cancel_ids.contains(&id)
                        || settled_check_ids.contains(&tx.check_id)
                    {
                        drc_check_cancel_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_check_cancel_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    for tx in &block.account_transfers {
        let id = tx.transfer_id();
        let drc_ticket_snap = if tx.asset == NativeAssetId::DRC {
            snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.from))?
        } else {
            Vec::new()
        };
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_account_transfer_checked(&lane, tx, auth, &mut op_batch, &mut acct_journal) {
            Ok(()) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    tx.asset,
                    tx.fee.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                if tx.asset == NativeAssetId::DRC {
                    journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                }
                seen_account_ids.insert(id);
                account_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_account_ids.contains(&id) {
                    account_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    account_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    for tx in &block.ovl_executions {
        let id = tx.tx_id();
        let ctx = auth.expect("execution auth checked above");
        let world_before = if tx.version == agora_types::OVL_EXECUTION_RAW_EVM_VERSION {
            snapshot_meta_keys(&lane, &[OVL_EVM_WORLD_KEY.to_vec()])?
        } else {
            Vec::new()
        };
        let selected = OvlSelectedOrder {
            hash: block.id().0,
            parent_hash: block
                .header
                .parents
                .first()
                .copied()
                .unwrap_or(Hash::ZERO)
                .0,
            timestamp: block.header.timestamp_ms / 1000,
        };
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_ovl_execution_with_block(
            &lane,
            tx,
            ctx,
            Some(&selected),
            &mut op_batch,
            &mut acct_journal,
        ) {
            Ok(receipt) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::OVL,
                    receipt.fee_paid,
                )?;
                lane.write_batch(op_batch.clone())?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.stake_meta_before.extend(world_before);
                seen_execution_ids.insert(id);
                execution_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_execution_ids.contains(&id) {
                    execution_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    execution_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    for tx in &block.stake_ops {
        let id = tx.stake_tx_id();
        let ctx = auth.expect("stake auth checked above");
        let params = params_for_stake_asset(tx.asset)?;
        let actor_before = load_account(&lane, tx.asset, &tx.actor)?;
        let snap = snapshot_meta_keys(&lane, &stake_meta_keys_touched(tx))?;
        let drc_ticket_snap = if tx.asset == NativeAssetId::DRC {
            snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.actor))?
        } else {
            Vec::new()
        };
        let mut op_batch = WriteBatch::new();
        match apply_signed_stake_tx(&lane, &mut op_batch, tx, ctx, &params) {
            Ok(()) => {
                lane.write_batch(op_batch.clone())?;
                batch.append(op_batch);
                journal
                    .account_before
                    .push((tx.asset, tx.actor, actor_before));
                journal.stake_meta_before.extend(snap);
                if tx.asset == NativeAssetId::DRC {
                    journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                }
                seen_stake_ids.insert(id);
                stake_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_stake_ids.contains(&id) {
                    stake_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    stake_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    // Regular-key state is fixed before policy/preauth/payment lanes so later
    // operations observe the key installed earlier in this block.
    for tx in &block.drc_regular_keys {
        let id = tx.regular_key_tx_id();
        let ctx = auth.expect("DRC regular-key auth checked above");
        let meta_before = snapshot_meta_keys(&lane, &drc_regular_key_meta_keys(tx))?;
        let drc_ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_drc_regular_key(&lane, tx, ctx, &mut op_batch, &mut acct_journal) {
            Ok(_) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::DRC,
                    tx.fee.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                assert_drc_recovery_invariant(&lane, &tx.owner)?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.drc_regular_key_meta_before.extend(meta_before);
                journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                seen_regular_key_ids.insert(id);
                drc_regular_key_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_regular_key_ids.contains(&id) {
                    drc_regular_key_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    drc_regular_key_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    // Signer-list state is fixed after regular-key rotation and before policy lanes.
    for tx in &block.drc_signer_lists {
        let id = tx.signer_list_tx_id();
        let ctx = auth.expect("DRC signer-list auth checked above");
        let meta_before = snapshot_meta_keys(&lane, &drc_signer_list_meta_keys(tx))?;
        let drc_ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_drc_signer_list(&lane, tx, ctx, &mut op_batch, &mut acct_journal) {
            Ok(_) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::DRC,
                    tx.fee.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                assert_drc_recovery_invariant(&lane, &tx.owner)?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.drc_signer_list_meta_before.extend(meta_before);
                journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                seen_signer_list_ids.insert(id);
                drc_signer_list_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_signer_list_ids.contains(&id) {
                    drc_signer_list_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    drc_signer_list_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    // Recipient policy is evaluated before payments, so set/clear operations in
    // this block deterministically govern every later payment in the payment lane.
    for tx in &block.drc_account_policies {
        let id = tx.policy_tx_id();
        let ctx = auth.expect("DRC account-policy auth checked above");
        let meta_before = snapshot_meta_keys(&lane, &drc_account_policy_meta_keys(tx))?;
        let drc_ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.account))?;
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_drc_account_policy(&lane, tx, ctx, &mut op_batch, &mut acct_journal) {
            Ok(_) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::DRC,
                    tx.fee.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                assert_drc_recovery_invariant(&lane, &tx.account)?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.drc_policy_meta_before.extend(meta_before);
                journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                seen_policy_ids.insert(id);
                drc_policy_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_policy_ids.contains(&id) {
                    drc_policy_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    drc_policy_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    // Policy state is fixed before address grants/revokes, and both lanes are
    // fixed before payments. This is the canonical DRC same-block order.
    for tx in &block.drc_deposit_preauths {
        let id = tx.preauth_tx_id();
        let ctx = auth.expect("DRC deposit-preauthorization auth checked above");
        let meta_before = snapshot_meta_keys(&lane, &drc_deposit_preauth_meta_keys(tx))?;
        let drc_ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_drc_deposit_preauth(&lane, tx, ctx, &mut op_batch, &mut acct_journal) {
            Ok(_) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::DRC,
                    tx.fee.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.drc_deposit_preauth_meta_before.extend(meta_before);
                journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                seen_deposit_preauth_ids.insert(id);
                drc_deposit_preauth_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_deposit_preauth_ids.contains(&id) {
                    drc_deposit_preauth_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    drc_deposit_preauth_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    for tx in &block.drc_payments {
        let id = tx.payment_id();
        let ctx = auth.expect("payment auth checked above");
        let meta_before = snapshot_meta_keys(&lane, &payment_meta_keys(tx))?;
        let drc_ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.from))?;
        let mut op_batch = WriteBatch::new();
        let mut acct_journal = AccountJournal::default();
        match apply_drc_payment_with_blue_score(
            &lane,
            tx,
            ctx,
            application_blue_score,
            &mut op_batch,
            &mut acct_journal,
        ) {
            Ok(receipt) => {
                apply_accepted_account_fee(
                    &lane,
                    &mut op_batch,
                    journal,
                    NativeAssetId::DRC,
                    receipt.fee_paid.as_base_units(),
                )?;
                lane.write_batch(op_batch.clone())?;
                batch.append(op_batch);
                journal.account_before.extend(acct_journal.before);
                journal.payment_meta_before.extend(meta_before);
                journal.drc_ticket_meta_before.extend(drc_ticket_snap);
                seen_payment_ids.insert(id);
                payment_statuses.push(TransactionAcceptance::Accepted);
            }
            Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                if seen_payment_ids.contains(&id) {
                    payment_statuses.push(TransactionAcceptance::ExactDuplicate);
                } else {
                    payment_statuses.push(TransactionAcceptance::ConflictLost);
                }
            }
            Err(err) => return Err(err),
        }
    }

    let paychan_blue_score = if !block.drc_payment_channel_creates.is_empty()
        || !block.drc_payment_channel_funds.is_empty()
        || !block.drc_payment_channel_claims.is_empty()
        || !block.drc_payment_channel_closes.is_empty()
    {
        Some(application_blue_score.ok_or_else(|| {
            StateError::InvalidTx(
                "DRC payment channel operations require a consensus application blue score".into(),
            )
        })?)
    } else {
        None
    };

    if let Some(paychan_blue_score) = paychan_blue_score {
        for tx in &block.drc_payment_channel_creates {
            let id = tx.channel_id();
            let ctx = auth.expect("DRC payment channel auth checked above");
            let meta_before = snapshot_meta_keys(&lane, &payment_channel_meta_keys_for_create(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_payment_channel_create(
                &lane,
                tx,
                ctx,
                paychan_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_payment_channel_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_payment_channel_create_ids.insert(id);
                    drc_payment_channel_create_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_payment_channel_create_ids.contains(&id) {
                        drc_payment_channel_create_statuses
                            .push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_payment_channel_create_statuses
                            .push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_payment_channel_funds {
            let id = tx.fund_tx_id();
            if settled_payment_channel_ids.contains(&tx.channel_id) {
                drc_payment_channel_fund_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC payment channel auth checked above");
            let live = load_drc_payment_channel_live(&lane, &tx.channel_id)?;
            let meta_before = if let Some(ref live) = live {
                snapshot_meta_keys(
                    &lane,
                    &payment_channel_meta_keys_for_fund(&live.channel_id, &live.owner, &id),
                )?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_payment_channel_fund(
                &lane,
                tx,
                ctx,
                paychan_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_payment_channel_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_payment_channel_fund_ids.insert(id);
                    drc_payment_channel_fund_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_payment_channel_fund_ids.contains(&id) {
                        drc_payment_channel_fund_statuses
                            .push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_payment_channel_fund_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_payment_channel_claims {
            let id = tx.claim_tx_id();
            if settled_payment_channel_ids.contains(&tx.channel_id) {
                drc_payment_channel_claim_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC payment channel auth checked above");
            let live = load_drc_payment_channel_live(&lane, &tx.channel_id)?;
            let meta_before = if let Some(ref live) = live {
                snapshot_meta_keys(
                    &lane,
                    &payment_channel_meta_keys_for_claim(&live.channel_id, &live.owner, &id),
                )?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_payment_channel_claim(
                &lane,
                tx,
                ctx,
                paychan_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(_) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_payment_channel_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_payment_channel_claim_ids.insert(id);
                    drc_payment_channel_claim_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_payment_channel_claim_ids.contains(&id) {
                        drc_payment_channel_claim_statuses
                            .push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_payment_channel_claim_statuses
                            .push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_payment_channel_closes {
            let id = tx.close_tx_id();
            if settled_payment_channel_ids.contains(&tx.channel_id) {
                drc_payment_channel_close_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC payment channel auth checked above");
            let live = load_drc_payment_channel_live(&lane, &tx.channel_id)?;
            let meta_before = if let Some(ref live) = live {
                let keys = match tx.close_kind {
                    agora_types::DrcPaymentChannelCloseKind::OwnerScheduleClose => {
                        payment_channel_meta_keys_for_schedule_close(
                            &live.channel_id,
                            &live.owner,
                            &id,
                        )
                    }
                    _ => payment_channel_meta_keys_for_mutating(&live.channel_id, &live.owner),
                };
                snapshot_meta_keys(&lane, &keys)?
            } else {
                Vec::new()
            };
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_payment_channel_close(
                &lane,
                tx,
                ctx,
                paychan_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(maybe_receipt) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_payment_channel_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_payment_channel_close_ids.insert(id);
                    if maybe_receipt.is_some() {
                        settled_payment_channel_ids.insert(tx.channel_id);
                    }
                    drc_payment_channel_close_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_payment_channel_close_ids.contains(&id)
                        || settled_payment_channel_ids.contains(&tx.channel_id)
                    {
                        drc_payment_channel_close_statuses
                            .push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_payment_channel_close_statuses
                            .push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    let trust_blue_score = if !block.drc_trust_line_sets.is_empty()
        || !block.drc_issued_transfers.is_empty()
        || !block.drc_issued_asset_policy_sets.is_empty()
        || !block.drc_trust_line_issuer_controls.is_empty()
        || !block.drc_issued_clawbacks.is_empty()
    {
        Some(application_blue_score.ok_or_else(|| {
                StateError::InvalidTx(
                    "DRC trust-line and issued-control operations require a consensus application blue score".into(),
                )
            })?)
    } else {
        None
    };

    if let Some(trust_blue_score) = trust_blue_score {
        for tx in &block.drc_issued_asset_policy_sets {
            let id = tx.policy_set_tx_id();
            if seen_issued_policy_set_ids.contains(&id) {
                drc_issued_asset_policy_set_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC issued-control auth checked above");
            let meta_before = snapshot_meta_keys(&lane, &issued_controls_meta_keys_for_policy(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.issuer))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_issued_asset_policy_set(
                &lane,
                tx,
                ctx,
                &mut op_batch,
                &mut acct_journal,
                trust_blue_score,
            ) {
                Ok(meta) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_trust_line_meta_before.extend(meta_before);
                    journal.drc_trust_line_meta_before.extend(meta);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_issued_policy_set_ids.insert(id);
                    drc_issued_asset_policy_set_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_issued_policy_set_ids.contains(&id) {
                        drc_issued_asset_policy_set_statuses
                            .push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_issued_asset_policy_set_statuses
                            .push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_trust_line_issuer_controls {
            let id = tx.issuer_control_tx_id();
            if seen_issuer_control_ids.contains(&id) {
                drc_trust_line_issuer_control_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC issued-control auth checked above");
            let meta_before =
                snapshot_meta_keys(&lane, &issued_controls_meta_keys_for_issuer_control(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.issuer))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_trust_line_issuer_control(
                &lane,
                tx,
                ctx,
                &mut op_batch,
                &mut acct_journal,
                trust_blue_score,
            ) {
                Ok(meta) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_trust_line_meta_before.extend(meta_before);
                    journal.drc_trust_line_meta_before.extend(meta);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_issuer_control_ids.insert(id);
                    drc_trust_line_issuer_control_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_issuer_control_ids.contains(&id) {
                        drc_trust_line_issuer_control_statuses
                            .push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_trust_line_issuer_control_statuses
                            .push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_trust_line_sets {
            let id = tx.trust_line_set_tx_id();
            if seen_trust_line_set_ids.contains(&id) {
                drc_trust_line_set_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC trust-line auth checked above");
            let meta_before = snapshot_meta_keys(&lane, &trust_line_set_meta_keys(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.holder))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_trust_line_set(
                &lane,
                tx,
                ctx,
                trust_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(()) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_trust_line_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_trust_line_set_ids.insert(id);
                    if tx.limit.is_zero() {
                        deleted_trust_line_assets.insert((tx.holder, tx.asset_id().asset_key()));
                    }
                    drc_trust_line_set_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_trust_line_set_ids.contains(&id) {
                        drc_trust_line_set_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_trust_line_set_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_issued_transfers {
            let id = tx.issued_transfer_tx_id();
            if seen_issued_transfer_ids.contains(&id) {
                drc_issued_transfer_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let asset = tx.asset_id();
            let asset_key = asset.asset_key();
            if deleted_trust_line_assets.contains(&(tx.sender, asset_key))
                || (tx.recipient != tx.sender
                    && deleted_trust_line_assets.contains(&(tx.recipient, asset_key)))
            {
                drc_issued_transfer_statuses.push(TransactionAcceptance::ConflictLost);
                continue;
            }
            let ctx = auth.expect("DRC trust-line auth checked above");
            let meta_before = snapshot_meta_keys(&lane, &issued_transfer_meta_keys(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.sender))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_issued_transfer(
                &lane,
                tx,
                ctx,
                trust_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(()) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_trust_line_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_issued_transfer_ids.insert(id);
                    drc_issued_transfer_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_issued_transfer_ids.contains(&id) {
                        drc_issued_transfer_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_issued_transfer_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }

        for tx in &block.drc_issued_clawbacks {
            let id = tx.clawback_tx_id();
            if seen_issued_clawback_ids.contains(&id) {
                drc_issued_clawback_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let asset_key = tx.asset_id().asset_key();
            if deleted_trust_line_assets.contains(&(tx.holder, asset_key)) {
                drc_issued_clawback_statuses.push(TransactionAcceptance::ConflictLost);
                continue;
            }
            let ctx = auth.expect("DRC issued-control auth checked above");
            let meta_before =
                snapshot_meta_keys(&lane, &issued_controls_meta_keys_for_clawback(tx))?;
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.issuer))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_issued_clawback(
                &lane,
                tx,
                ctx,
                &mut op_batch,
                &mut acct_journal,
                trust_blue_score,
            ) {
                Ok(meta) => {
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_trust_line_meta_before.extend(meta_before);
                    journal.drc_trust_line_meta_before.extend(meta);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_issued_clawback_ids.insert(id);
                    drc_issued_clawback_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_issued_clawback_ids.contains(&id) {
                        drc_issued_clawback_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_issued_clawback_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    if !block.drc_offer_creates.is_empty() || !block.drc_offer_cancels.is_empty() {
        let offer_blue_score = application_blue_score.ok_or_else(|| {
            StateError::InvalidTx(
                "DRC offer operations require a consensus application blue score".into(),
            )
        })?;
        let mut block_steps_remaining = agora_types::DRC_MAX_OFFER_MATCHES_PER_BLOCK;
        for tx in &block.drc_offer_creates {
            let id = tx.offer_id();
            if seen_offer_create_ids.contains(&id) {
                drc_offer_create_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC offer auth checked above");
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.owner))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_offer_create(
                &lane,
                tx,
                ctx,
                offer_blue_score,
                DrcOfferApplyLimits {
                    block_steps_remaining,
                },
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(applied) => {
                    let meta_before = snapshot_meta_keys(&lane, &applied.meta_keys)?;
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_offer_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    block_steps_remaining = block_steps_remaining.saturating_sub(applied.steps);
                    seen_offer_create_ids.insert(id);
                    drc_offer_create_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_offer_create_ids.contains(&id) {
                        drc_offer_create_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_offer_create_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        for tx in &block.drc_offer_cancels {
            let id = tx.cancel_tx_id();
            if seen_offer_cancel_ids.contains(&id) {
                drc_offer_cancel_statuses.push(TransactionAcceptance::ExactDuplicate);
                continue;
            }
            let ctx = auth.expect("DRC offer auth checked above");
            let ticket_snap = snapshot_meta_keys(&lane, &drc_ticket_meta_keys(&tx.submitter))?;
            let mut op_batch = WriteBatch::new();
            let mut acct_journal = AccountJournal::default();
            match apply_drc_offer_cancel(
                &lane,
                tx,
                ctx,
                offer_blue_score,
                &mut op_batch,
                &mut acct_journal,
            ) {
                Ok(applied) => {
                    let meta_before = snapshot_meta_keys(&lane, &applied.meta_keys)?;
                    apply_accepted_account_fee(
                        &lane,
                        &mut op_batch,
                        journal,
                        NativeAssetId::DRC,
                        tx.fee.as_base_units(),
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.account_before.extend(acct_journal.before);
                    journal.drc_offer_meta_before.extend(meta_before);
                    journal.drc_ticket_meta_before.extend(ticket_snap);
                    seen_offer_cancel_ids.insert(id);
                    drc_offer_cancel_statuses.push(TransactionAcceptance::Accepted);
                }
                Err(err) if mode == ApplyMode::Virtual && is_lane_soft_conflict(&err) => {
                    if seen_offer_cancel_ids.contains(&id) {
                        drc_offer_cancel_statuses.push(TransactionAcceptance::ExactDuplicate);
                    } else {
                        drc_offer_cancel_statuses.push(TransactionAcceptance::ConflictLost);
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    if !block.data_commitments.is_empty() {
        let ctx = auth.expect("DA auth checked above");
        let fingerprint = ctx
            .data_availability_network_fingerprint
            .as_ref()
            .filter(|fingerprint| **fingerprint != Hash::ZERO)
            .ok_or_else(|| {
                StateError::InvalidTx("data commitment requires a DA network fingerprint".into())
            })?;
        for authorization in &block.data_commitments {
            let mut op_batch = WriteBatch::new();
            let mut meta_before = Vec::new();
            let status = apply_data_commitment(
                &lane,
                authorization,
                &ctx.chain_id,
                &ctx.genesis,
                fingerprint,
                block.id(),
                &mut op_batch,
                &mut meta_before,
            )?;
            match status {
                TransactionAcceptance::Accepted => {
                    debit_da_inclusion_fee(
                        &lane,
                        &authorization.operator,
                        authorization.authorization_id(),
                        &mut op_batch,
                        journal,
                        spent_in_block,
                        created_in_block,
                        &mut meta_before,
                    )?;
                    lane.write_batch(op_batch.clone())?;
                    batch.append(op_batch);
                    journal.data_availability_meta_before.extend(meta_before);
                    data_commitment_statuses.push(status);
                }
                TransactionAcceptance::ExactDuplicate | TransactionAcceptance::ConflictLost
                    if mode == ApplyMode::Virtual =>
                {
                    data_commitment_statuses.push(status);
                }
                TransactionAcceptance::ExactDuplicate | TransactionAcceptance::ConflictLost => {
                    return Err(StateError::InvalidTx(format!(
                        "data commitment not accepted: {status}"
                    )));
                }
                TransactionAcceptance::Invalid => {
                    return Err(StateError::InvalidTx(
                        "invalid data commitment acceptance state".into(),
                    ));
                }
            }
        }
    }

    if !block.passport_attestations.is_empty() {
        let ctx = auth.expect("passport auth checked above");
        let mut seen_ids = std::collections::HashSet::new();
        for attestation in &block.passport_attestations {
            let id = attestation.attestation_id();
            if !seen_ids.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate passport attestation in block".into(),
                ));
            }
            let keys = vec![
                crate::passport_record_key(&id),
                crate::passport_issuer_nonce_key(&attestation.issuer),
                crate::community_summary_key(),
            ];
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            let mut op_batch = WriteBatch::new();
            register_passport_attestation_into(&mut op_batch, &lane, attestation, ctx)?;
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
    }

    if !block.hub_registrations.is_empty()
        || !block.grant_registrations.is_empty()
        || !block.mission_registrations.is_empty()
    {
        let ctx = auth.expect("community registration auth checked above");
        let mut seen_hubs = std::collections::HashSet::new();
        for registration in &block.hub_registrations {
            let id = registration.registration_id();
            if !seen_hubs.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate hub registration in block".into(),
                ));
            }
            let coordinator = registration
                .first_coordinator()
                .ok_or_else(|| StateError::InvalidTx("hub coordinators must be nonempty".into()))?;
            let mut keys = vec![
                crate::hub_record_key(&id),
                crate::hub_coordinator_nonce_key(&coordinator),
                crate::community_summary_key(),
            ];
            for coordinator in &registration.coordinators {
                keys.push(crate::active_hub_coordinator_key(coordinator));
            }
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            let mut op_batch = WriteBatch::new();
            register_signed_hub_into(&mut op_batch, &lane, registration, ctx)?;
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
        let mut seen_grants = std::collections::HashSet::new();
        for registration in &block.grant_registrations {
            let id = registration.registration_id();
            if !seen_grants.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate grant registration in block".into(),
                ));
            }
            let keys = vec![
                crate::grant_record_key(&id),
                crate::grant_registrar_nonce_key(&registration.registrar),
                crate::community_summary_key(),
            ];
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            let mut op_batch = WriteBatch::new();
            register_signed_grant_into(&mut op_batch, &lane, registration, ctx)?;
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
        let mut seen_missions = std::collections::HashSet::new();
        for registration in &block.mission_registrations {
            let id = registration.registration_id();
            if !seen_missions.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate mission registration in block".into(),
                ));
            }
            let keys = vec![
                crate::mission_record_key(&id),
                crate::mission_sponsor_nonce_key(&registration.sponsor),
                crate::community_summary_key(),
            ];
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            let mut op_batch = WriteBatch::new();
            register_signed_mission_into(&mut op_batch, &lane, registration, ctx)?;
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
    }

    if !block.treasury_disbursements.is_empty() {
        let ctx = auth.expect("treasury disbursement auth checked above");
        let mut seen_ids = std::collections::HashSet::new();
        for spend in &block.treasury_disbursements {
            let id = spend.disbursement_id();
            if !seen_ids.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate treasury disbursement in block".into(),
                ));
            }
            let mut keys = vec![
                treasury_balance_key(spend.treasury),
                treasury_nonce_record_key(spend.treasury),
                treasury_disbursement_record_key(&id),
            ];
            if matches!(
                spend.treasury.asset(),
                NativeAssetId::OVL | NativeAssetId::DRC
            ) {
                keys.push(crate::accounts::account_key(
                    spend.treasury.asset(),
                    &spend.beneficiary,
                ));
            }
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            if matches!(
                spend.treasury.asset(),
                NativeAssetId::OVL | NativeAssetId::DRC
            ) {
                let prior = load_account(&lane, spend.treasury.asset(), &spend.beneficiary)?;
                journal
                    .account_before
                    .push((spend.treasury.asset(), spend.beneficiary, prior));
            }
            let mut op_batch = WriteBatch::new();
            let created = apply_treasury_disbursement_into(&mut op_batch, &lane, spend, ctx)?;
            if let Some(op) = created {
                journal.created.push(op);
                created_in_block.insert(
                    op,
                    TxOut {
                        value: spend.amount,
                        address: spend.beneficiary,
                    },
                );
            }
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
    }

    if !block.vesting_unlocks.is_empty() {
        let ctx = auth.expect("vesting unlock auth checked above");
        let now_ms = block.header.timestamp_ms;
        let mut seen_ids = std::collections::HashSet::new();
        for claim in &block.vesting_unlocks {
            let id = claim.unlock_id();
            if !seen_ids.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate vesting unlock in block".into(),
                ));
            }
            let mut keys = vec![
                vesting_unlocked_record_key(&claim.schedule_id),
                vesting_nonce_record_key(&claim.beneficiary),
                vesting_claim_record_key(&id),
            ];
            if matches!(claim.asset, NativeAssetId::OVL | NativeAssetId::DRC) {
                keys.push(crate::accounts::account_key(
                    claim.asset,
                    &claim.beneficiary,
                ));
            }
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            if matches!(claim.asset, NativeAssetId::OVL | NativeAssetId::DRC) {
                let prior = load_account(&lane, claim.asset, &claim.beneficiary)?;
                journal
                    .account_before
                    .push((claim.asset, claim.beneficiary, prior));
            }
            let mut op_batch = WriteBatch::new();
            let created = apply_vesting_unlock_into(&mut op_batch, &lane, claim, ctx, now_ms)?;
            if let Some(op) = created {
                journal.created.push(op);
                created_in_block.insert(
                    op,
                    TxOut {
                        value: claim.amount,
                        address: claim.beneficiary,
                    },
                );
            }
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
    }

    if !block.civic_proposals.is_empty() {
        let ctx = auth.expect("civic proposal auth checked above");
        let now_ms = block.header.timestamp_ms;
        let mut seen_ids = std::collections::HashSet::new();
        for tx in &block.civic_proposals {
            let id = tx.proposal_id();
            if !seen_ids.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate civic proposal in block".into(),
                ));
            }
            let keys = vec![
                civic_proposal_record_key(&id),
                civic_author_nonce_key(&tx.author),
                civic_summary_key().to_vec(),
            ];
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            let mut op_batch = WriteBatch::new();
            apply_civic_proposal_into(&mut op_batch, &lane, tx, ctx, now_ms)?;
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
    }

    if !block.civic_votes.is_empty() {
        let ctx = auth.expect("civic vote auth checked above");
        let now_ms = block.header.timestamp_ms;
        let mut seen_ids = std::collections::HashSet::new();
        for tx in &block.civic_votes {
            let id = tx.vote_id();
            if !seen_ids.insert(id) {
                return Err(StateError::InvalidTx(
                    "duplicate civic vote in block".into(),
                ));
            }
            let keys = vec![
                civic_proposal_record_key(&tx.proposal_id),
                civic_ballot_record_key(&tx.proposal_id, &tx.voter),
                civic_voter_nonce_key(&tx.voter),
                civic_summary_key().to_vec(),
            ];
            let meta_before = snapshot_meta_keys(&lane, &keys)?;
            let mut op_batch = WriteBatch::new();
            apply_civic_vote_into(&mut op_batch, &lane, tx, ctx, now_ms)?;
            lane.write_batch(op_batch.clone())?;
            batch.append(op_batch);
            journal.passport_meta_before.extend(meta_before);
        }
    }

    Ok((
        drc_ticket_create_statuses,
        drc_escrow_create_statuses,
        drc_escrow_finish_statuses,
        drc_escrow_cancel_statuses,
        drc_check_create_statuses,
        drc_check_cash_statuses,
        drc_check_cancel_statuses,
        drc_payment_channel_create_statuses,
        drc_payment_channel_fund_statuses,
        drc_payment_channel_claim_statuses,
        drc_payment_channel_close_statuses,
        drc_trust_line_set_statuses,
        drc_issued_transfer_statuses,
        drc_issued_asset_policy_set_statuses,
        drc_trust_line_issuer_control_statuses,
        drc_issued_clawback_statuses,
        drc_offer_create_statuses,
        drc_offer_cancel_statuses,
        account_statuses,
        execution_statuses,
        stake_statuses,
        drc_regular_key_statuses,
        drc_signer_list_statuses,
        drc_policy_statuses,
        drc_deposit_preauth_statuses,
        payment_statuses,
        data_commitment_statuses,
    ))
}

/// Transfers that still have spendable inputs in `store` (plus in-block creates).
fn selectable_transfers<'a>(
    store: &StateStore,
    block: &'a Block,
    auth: Option<&TxAuthContext>,
    mode: ApplyMode,
) -> Result<Vec<(&'a Transaction, u64)>, StateError> {
    let mut out = Vec::new();
    let mut reserved: HashSet<OutPoint> = HashSet::new();
    let mut created: HashMap<OutPoint, TxOut> = HashMap::new();
    // Seed created with coinbase outs that will apply (non-duplicate).
    for tx in &block.transactions {
        if tx.inputs.is_empty() {
            if mode == ApplyMode::Virtual && coinbase_outpoints_exist(store, tx)? {
                continue;
            }
            let tx_id = tx.tx_id();
            for (index, o) in tx.outputs.iter().enumerate() {
                created.insert(
                    OutPoint {
                        tx_id,
                        index: index as u32,
                    },
                    o.clone(),
                );
            }
        }
    }
    for tx in &block.transactions {
        if tx.inputs.is_empty() {
            continue;
        }
        // Auth must be valid even for txs we may skip under Virtual
        // (except we only require auth when selecting — skipped later also verify).
        if mode == ApplyMode::Strict {
            let _ = verify_and_signer(tx, auth)?;
        }
        let mut ok = true;
        let mut input_value = 0u64;
        // Do not mutate `reserved` until the tx is fully selectable — a partial
        // soft-skip must not poison later spends of the same inputs.
        let mut pending_reserve: Vec<OutPoint> = Vec::new();
        for input in &tx.inputs {
            let op = input.previous_outpoint;
            if reserved.contains(&op) || pending_reserve.contains(&op) {
                ok = false;
                break;
            }
            let utxo = if let Some(c) = created.get(&op) {
                c.clone()
            } else {
                match store.get_cf(ColumnFamily::Utxo, &outpoint_key(&op))? {
                    Some(bytes) => TxOut::try_from_slice(&bytes)
                        .map_err(|e| StateError::Storage(e.to_string()))?,
                    None => {
                        ok = false;
                        break;
                    }
                }
            };
            input_value = input_value
                .checked_add(utxo.value.as_base_units())
                .ok_or_else(|| StateError::InvalidTx("input value overflow".into()))?;
            pending_reserve.push(op);
        }
        if !ok {
            if mode == ApplyMode::Strict {
                // Fall through to apply_transfer which reports the precise error.
                out.push((tx, 0));
            }
            continue;
        }
        let mut output_value = 0u64;
        for o in &tx.outputs {
            output_value = output_value
                .checked_add(o.value.as_base_units())
                .ok_or_else(|| StateError::InvalidTx("output value overflow".into()))?;
        }
        if input_value < output_value {
            // Semantic failure — not a soft-skippable duplicate/conflict.
            return Err(StateError::InvalidTx(format!(
                "insufficient funds: in={input_value} out={output_value}"
            )));
        }
        let fee = input_value - output_value;
        for op in pending_reserve {
            reserved.insert(op);
        }
        let tx_id = tx.tx_id();
        for (index, o) in tx.outputs.iter().enumerate() {
            created.insert(
                OutPoint {
                    tx_id,
                    index: index as u32,
                },
                o.clone(),
            );
        }
        out.push((tx, fee));
    }
    Ok(out)
}

fn coinbase_outpoints_exist(store: &StateStore, tx: &Transaction) -> Result<bool, StateError> {
    let tx_id = tx.tx_id();
    for index in 0..tx.outputs.len() {
        let op = OutPoint {
            tx_id,
            index: index as u32,
        };
        if store
            .get_cf(ColumnFamily::Utxo, &outpoint_key(&op))?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn apply_coinbase(
    store: &StateStore,
    tx: &Transaction,
    coinbase_reward: u64,
    batch: &mut WriteBatch,
    journal: &mut UtxoJournal,
    created_in_block: &mut HashMap<OutPoint, TxOut>,
    coinbase_created: &mut HashSet<OutPoint>,
) -> Result<u64, StateError> {
    if tx.outputs.is_empty() {
        return Err(StateError::Coinbase("coinbase has no outputs".into()));
    }
    let mut total = 0u64;
    for out in &tx.outputs {
        total = total
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::Coinbase("output overflow".into()))?;
    }
    if total > coinbase_reward {
        return Err(StateError::Coinbase(format!(
            "coinbase {total} exceeds reward {coinbase_reward}"
        )));
    }
    create_outputs(
        store,
        batch,
        tx,
        journal,
        created_in_block,
        Some(coinbase_created),
    )?;
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
fn apply_transfer(
    store: &StateStore,
    tx: &Transaction,
    auth: Option<&TxAuthContext>,
    batch: &mut WriteBatch,
    journal: &mut UtxoJournal,
    spent_in_block: &mut HashSet<OutPoint>,
    created_in_block: &mut HashMap<OutPoint, TxOut>,
    coinbase_created: &HashSet<OutPoint>,
) -> Result<(), StateError> {
    let signer = verify_and_signer(tx, auth)?;

    let mut input_value = 0u64;
    let mut pending_spends: Vec<(OutPoint, TxOut)> = Vec::new();

    for input in &tx.inputs {
        let op = input.previous_outpoint;
        if spent_in_block.contains(&op) {
            return Err(StateError::DoubleSpend(format!(
                "{}:{}",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        if coinbase_created.contains(&op) {
            return Err(StateError::ImmatureCoinbase(format!(
                "{}:{} (same-block)",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        let out = if let Some(created) = created_in_block.get(&op) {
            created.clone()
        } else {
            load_utxo(store, &op)?
        };
        if out.address != signer {
            return Err(StateError::InvalidTx(format!(
                "input {}:{} not owned by signer",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        input_value = input_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("input value overflow".into()))?;
        pending_spends.push((op, out));
    }

    let mut output_value = 0u64;
    for out in &tx.outputs {
        output_value = output_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("output value overflow".into()))?;
    }
    if input_value < output_value {
        return Err(StateError::InvalidTx(format!(
            "insufficient funds: in={input_value} out={output_value}"
        )));
    }

    for (op, out) in pending_spends {
        spend_utxo(batch, &op, &out, journal, spent_in_block, created_in_block);
    }
    create_outputs(store, batch, tx, journal, created_in_block, None)
}

fn verify_and_signer(
    tx: &Transaction,
    auth: Option<&TxAuthContext>,
) -> Result<agora_types::Address, StateError> {
    match auth {
        Some(ctx) => {
            verify_transaction_bound(tx, &ctx.chain_id, &ctx.genesis)
                .map_err(|e| StateError::InvalidTx(e.to_string()))?;
            if tx.public_key.len() != 33 {
                return Err(StateError::InvalidTx("bad pubkey".into()));
            }
            let mut pubkey: PublicKeyBytes = [0u8; 33];
            pubkey.copy_from_slice(&tx.public_key);
            Ok(address_from_pubkey(&pubkey))
        }
        None => signer_address(tx).map_err(|e| StateError::InvalidTx(e.to_string())),
    }
}

/// Collect spendable TLT UTXOs for `address`, skipping already-spent outpoints.
pub fn collect_address_utxos(
    store: &StateStore,
    address: &Address,
    spent_in_block: &HashSet<OutPoint>,
) -> Result<Vec<(OutPoint, TxOut)>, StateError> {
    let mut found = Vec::new();
    store.for_each_cf(ColumnFamily::Utxo, |key, value| {
        let out = TxOut::try_from_slice(value).map_err(|e| StateError::Storage(e.to_string()))?;
        if &out.address != address || out.value.as_base_units() == 0 {
            return Ok(());
        }
        let op = outpoint_from_utxo_key(key)?;
        if spent_in_block.contains(&op) {
            return Ok(());
        }
        found.push((op, out));
        Ok(())
    })?;
    found.sort_by_key(|a| outpoint_key(&a.0));
    Ok(found)
}

fn outpoint_from_utxo_key(key: &[u8]) -> Result<OutPoint, StateError> {
    if key.len() != 36 {
        return Err(StateError::Storage("malformed UTXO key".into()));
    }
    let mut tx_id = [0u8; 32];
    tx_id.copy_from_slice(&key[..32]);
    let mut index_bytes = [0u8; 4];
    index_bytes.copy_from_slice(&key[32..]);
    Ok(OutPoint {
        tx_id: Hash(tx_id),
        index: u32::from_le_bytes(index_bytes),
    })
}

/// Burn [`DA_INCLUSION_FEE_TLT`] from the operator's TLT UTXOs.
#[allow(clippy::too_many_arguments)]
fn debit_da_inclusion_fee(
    store: &StateStore,
    operator: &Address,
    authorization_id: Hash,
    batch: &mut WriteBatch,
    journal: &mut UtxoJournal,
    spent_in_block: &mut HashSet<OutPoint>,
    created_in_block: &mut HashMap<OutPoint, TxOut>,
    meta_before: &mut Vec<(Vec<u8>, Option<Vec<u8>>)>,
) -> Result<(), StateError> {
    let fee = DA_INCLUSION_FEE_TLT;
    let mut selected = Vec::new();
    let mut total = 0u64;
    for (op, out) in collect_address_utxos(store, operator, spent_in_block)? {
        if created_in_block.contains_key(&op) {
            continue;
        }
        total = total
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("DA fee input overflow".into()))?;
        selected.push((op, out));
        if total >= fee {
            break;
        }
    }
    let mut from_block: Vec<(OutPoint, TxOut)> = created_in_block
        .iter()
        .filter(|(op, out)| {
            &out.address == operator
                && !spent_in_block.contains(*op)
                && selected.iter().all(|(existing, _)| existing != *op)
        })
        .map(|(op, out)| (*op, out.clone()))
        .collect();
    from_block.sort_by_key(|a| outpoint_key(&a.0));
    for (op, out) in from_block {
        if total >= fee {
            break;
        }
        total = total
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("DA fee input overflow".into()))?;
        selected.push((op, out));
    }
    if total < fee {
        return Err(StateError::InvalidTx(format!(
            "DA inclusion fee: insufficient TLT (need {fee}, have {total})"
        )));
    }
    selected.sort_by_key(|a| outpoint_key(&a.0));
    let burned_key = burned_supply_key(NativeAssetId::TLT);
    meta_before.extend(snapshot_meta_keys(store, &[burned_key])?);
    burn_tlt_fee_into(store, batch, fee)?;
    for (op, out) in &selected {
        spend_utxo(batch, op, out, journal, spent_in_block, created_in_block);
    }
    let change = total - fee;
    if change > 0 {
        let change_op = da_fee_change_outpoint(&authorization_id);
        if spent_in_block.contains(&change_op) || created_in_block.contains_key(&change_op) {
            return Err(StateError::DuplicateOutpoint(format!(
                "{}:{}",
                change_op.tx_id.to_hex(),
                change_op.index
            )));
        }
        let change_out = TxOut {
            value: Amount::from_base_units(change),
            address: *operator,
        };
        let key = outpoint_key(&change_op);
        if store.get_cf(ColumnFamily::Utxo, &key)?.is_some() {
            return Err(StateError::DuplicateOutpoint(format!(
                "{}:{} (already in utxo set)",
                change_op.tx_id.to_hex(),
                change_op.index
            )));
        }
        let bytes = borsh::to_vec(&change_out).map_err(|e| StateError::Storage(e.to_string()))?;
        batch.put_cf(ColumnFamily::Utxo, &key, &bytes);
        journal.created.push(change_op);
        created_in_block.insert(change_op, change_out);
    }
    Ok(())
}

pub(crate) fn load_utxo(store: &StateStore, op: &OutPoint) -> Result<TxOut, StateError> {
    let key = outpoint_key(op);
    let bytes = store
        .get_cf(ColumnFamily::Utxo, &key)?
        .ok_or_else(|| StateError::MissingUtxo(format!("{}:{}", op.tx_id.to_hex(), op.index)))?;
    TxOut::try_from_slice(&bytes).map_err(|e| StateError::Storage(e.to_string()))
}

pub(crate) fn spend_utxo(
    batch: &mut WriteBatch,
    op: &OutPoint,
    out: &TxOut,
    journal: &mut UtxoJournal,
    spent_in_block: &mut HashSet<OutPoint>,
    created_in_block: &mut HashMap<OutPoint, TxOut>,
) {
    let key = outpoint_key(op);
    batch.delete_cf(ColumnFamily::Utxo, &key);
    if created_in_block.remove(op).is_some() {
        // Created earlier in this same block — drop from journal so revert is a no-op.
        journal.created.retain(|c| c != op);
    } else {
        journal.spent.push((*op, out.clone()));
    }
    spent_in_block.insert(*op);
}

fn create_outputs(
    store: &StateStore,
    batch: &mut WriteBatch,
    tx: &Transaction,
    journal: &mut UtxoJournal,
    created_in_block: &mut HashMap<OutPoint, TxOut>,
    mut coinbase_created: Option<&mut HashSet<OutPoint>>,
) -> Result<(), StateError> {
    let tx_id = tx.tx_id();
    for (index, out) in tx.outputs.iter().enumerate() {
        let op = OutPoint {
            tx_id,
            index: index as u32,
        };
        if created_in_block.contains_key(&op) {
            return Err(StateError::DuplicateOutpoint(format!(
                "{}:{}",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        let key = outpoint_key(&op);
        if store.get_cf(ColumnFamily::Utxo, &key)?.is_some() {
            return Err(StateError::DuplicateOutpoint(format!(
                "{}:{} (already in utxo set)",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        let bytes = borsh::to_vec(out).map_err(|e| StateError::Storage(e.to_string()))?;
        batch.put_cf(ColumnFamily::Utxo, &key, &bytes);
        journal.created.push(op);
        created_in_block.insert(op, out.clone());
        if let Some(set) = coinbase_created.as_deref_mut() {
            set.insert(op);
        }
    }
    Ok(())
}

/// Reverse a successful [`apply_block`] journal (best-effort atomicity for scaffolds).
pub fn revert_journal(store: &StateStore, journal: &UtxoJournal) -> Result<(), StateError> {
    let batch = revert_journal_batched(journal)?;
    store.write_batch(batch)
}

/// Build an uncommitted [`WriteBatch`] that reverses `journal`.
///
/// Callers can fold multiple unapply/apply journals into one batch with supply and
/// tip meta for a crash-safe multi-block reorg.
pub fn revert_journal_batched(journal: &UtxoJournal) -> Result<WriteBatch, StateError> {
    let mut batch = WriteBatch::new();
    for op in journal.created.iter().rev() {
        batch.delete_cf(ColumnFamily::Utxo, &outpoint_key(op));
    }
    for (op, out) in journal.spent.iter().rev() {
        let bytes = borsh::to_vec(out).map_err(|e| StateError::Storage(e.to_string()))?;
        batch.put_cf(ColumnFamily::Utxo, &outpoint_key(op), &bytes);
    }
    // Restore account/stake Meta in reverse so last-writer-wins for overlapping keys.
    for (asset, address, state) in journal.account_before.iter().rev() {
        put_account_into(&mut batch, *asset, address, state)?;
    }
    for (key, prior) in journal.stake_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.payment_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_policy_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_deposit_preauth_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_regular_key_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_signer_list_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_ticket_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_escrow_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_check_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_payment_channel_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_trust_line_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_ledger_index_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    for (key, prior) in journal.drc_offer_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    crate::tlt_covenant::revert_covenant_outputs(&mut batch, journal)?;
    revert_data_commitment_meta_into(&mut batch, &journal.data_availability_meta_before);
    for (key, prior) in journal.passport_meta_before.iter().rev() {
        match prior {
            Some(value) => batch.put_cf(ColumnFamily::Meta, key, value),
            None => batch.delete_cf(ColumnFamily::Meta, key),
        }
    }
    Ok(batch)
}

/// Read-only UTXO checks for mempool / gossip admission (does not mutate `cf_utxo`).
///
/// Rejects coinbase-shaped txs (`inputs` empty), missing / foreign / already-reserved
/// outpoints, and transfers whose outputs exceed input value.
/// Validate a mempool candidate against the live UTXO set.
///
/// Returns the implicit fee (`input − output`) on success.
pub fn validate_mempool_tx(
    store: &StateStore,
    tx: &Transaction,
    reserved: &HashSet<OutPoint>,
) -> Result<u64, StateError> {
    validate_mempool_tx_with_auth(store, tx, reserved, None)
}

/// Mempool validation with optional network-bound signatures.
pub fn validate_mempool_tx_with_auth(
    store: &StateStore,
    tx: &Transaction,
    reserved: &HashSet<OutPoint>,
    auth: Option<&TxAuthContext>,
) -> Result<u64, StateError> {
    if tx.inputs.is_empty() {
        return Err(StateError::InvalidTx(
            "coinbase not allowed in mempool".into(),
        ));
    }
    if tx.inputs.len() > agora_consensus::MAX_TX_INPUTS {
        return Err(StateError::BlockLimit(format!(
            "too many inputs: {} > {}",
            tx.inputs.len(),
            agora_consensus::MAX_TX_INPUTS
        )));
    }
    if tx.outputs.len() > agora_consensus::MAX_TX_OUTPUTS {
        return Err(StateError::BlockLimit(format!(
            "too many outputs: {} > {}",
            tx.outputs.len(),
            agora_consensus::MAX_TX_OUTPUTS
        )));
    }
    let tx_bytes = borsh::to_vec(tx).map_err(|e| StateError::Storage(e.to_string()))?;
    if tx_bytes.len() > agora_consensus::MAX_TX_BYTES {
        return Err(StateError::BlockLimit(format!(
            "tx too large: {} > {}",
            tx_bytes.len(),
            agora_consensus::MAX_TX_BYTES
        )));
    }
    let signer = verify_and_signer(tx, auth)?;

    let mut input_value = 0u64;
    let mut seen: HashSet<OutPoint> = HashSet::new();
    for input in &tx.inputs {
        let op = input.previous_outpoint;
        if !seen.insert(op) || reserved.contains(&op) {
            return Err(StateError::DoubleSpend(format!(
                "{}:{}",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        let out = load_utxo(store, &op)?;
        if out.address != signer {
            return Err(StateError::InvalidTx(format!(
                "input {}:{} not owned by signer",
                op.tx_id.to_hex(),
                op.index
            )));
        }
        input_value = input_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("input value overflow".into()))?;
    }

    let mut output_value = 0u64;
    for out in &tx.outputs {
        output_value = output_value
            .checked_add(out.value.as_base_units())
            .ok_or_else(|| StateError::InvalidTx("output value overflow".into()))?;
    }
    if input_value < output_value {
        return Err(StateError::InvalidTx(format!(
            "insufficient funds: in={input_value} out={output_value}"
        )));
    }
    Ok(input_value - output_value)
}

/// Sum of all UTXO values for `address` (same scan used by RPC balances).
pub fn balance_of(
    store: &StateStore,
    address: &agora_types::Address,
) -> Result<Amount, StateError> {
    let mut total = Amount::ZERO;
    store.for_each_cf(ColumnFamily::Utxo, |_key, value| {
        let out = TxOut::try_from_slice(value).map_err(|e| StateError::Storage(e.to_string()))?;
        if &out.address == address {
            total = total
                .checked_add(out.value)
                .ok_or_else(|| StateError::Storage("balance overflow".into()))?;
        }
        Ok(())
    })?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use agora_crypto::{
        derive_bip44, seed_from_mnemonic, sign_data_commitment_bound, sign_transaction, Bip44Path,
        KeyPair,
    };
    use agora_types::{
        Address, Amount, Block, BlockHeader, DataAvailabilityCommitment,
        DataCommitmentAuthorization, Hash, OutPoint, Transaction, TransactionAcceptance, TxIn,
        TxOut,
    };

    use super::*;
    use crate::genesis::GenesisBuilder;

    const PHRASE: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn signed_data_commitment(
        keypair: &KeyPair,
        sequence: u64,
        replay_nonce: u64,
        marker: u8,
        genesis: &Hash,
        fingerprint: &Hash,
    ) -> DataCommitmentAuthorization {
        let commitment = DataAvailabilityCommitment::agora_layers_ovolos_batch(
            "agora-ovolos-testnet-1".into(),
            Hash([1; 32]),
            Hash([marker; 32]),
            sequence,
            Hash([3; 32]),
            Hash([marker.wrapping_add(1); 32]),
            Hash([5; 32]),
            6,
            7,
        );
        let mut authorization =
            DataCommitmentAuthorization::unsigned(keypair.address(), replay_nonce, commitment);
        sign_data_commitment_bound(
            &mut authorization,
            keypair,
            "agora-trident-testnet-1",
            genesis,
            fingerprint,
        )
        .unwrap();
        authorization
    }

    #[test]
    fn apply_transfer_spends_premine_and_reverts() {
        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let from = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let to = derive_bip44(&seed, &Bip44Path::external(1))
            .unwrap()
            .address();

        let genesis_hash = GenesisBuilder::default()
            .with_premine_address(from.address())
            .ignite(&store)
            .unwrap();
        let genesis = {
            let bytes = store
                .get_cf(ColumnFamily::Hot, genesis_hash.as_bytes())
                .unwrap()
                .unwrap();
            Block::try_from_slice(&bytes).unwrap()
        };
        let premine_txid = genesis.transactions[0].tx_id();
        let premine = Amount::from_whole(10_000_000).unwrap();

        let mut tx = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: premine_txid,
                    index: 0,
                },
            }],
            vec![
                TxOut {
                    value: Amount::from_whole(1).unwrap(),
                    address: to,
                },
                TxOut {
                    value: Amount::from_base_units(
                        premine.as_base_units() - Amount::from_whole(1).unwrap().as_base_units(),
                    ),
                    address: from.address(),
                },
            ],
            1,
        );
        sign_transaction(&mut tx, &from).unwrap();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let txs = vec![coinbase, tx.clone()];
        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis_hash],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Block::compute_tx_root(&txs),
            },
            transactions: txs,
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
        };

        let journal = apply_block(&store, &block, 0).unwrap();
        assert_eq!(journal.fees, 0);
        assert_eq!(journal.subsidy, 0);
        assert_eq!(
            balance_of(&store, &to).unwrap().as_base_units(),
            Amount::from_whole(1).unwrap().as_base_units()
        );
        assert!(load_utxo(
            &store,
            &OutPoint {
                tx_id: premine_txid,
                index: 0
            }
        )
        .is_err());

        revert_journal(&store, &journal).unwrap();
        assert_eq!(balance_of(&store, &to).unwrap(), Amount::ZERO);
        assert_eq!(
            balance_of(&store, &from.address()).unwrap().as_base_units(),
            premine.as_base_units()
        );
        let _ = Address::ZERO;
        let _ = Hash::ZERO;
    }

    #[test]
    fn validate_mempool_tx_accepts_premine_spend() {
        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let from = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let to = derive_bip44(&seed, &Bip44Path::external(1))
            .unwrap()
            .address();
        let genesis_hash = GenesisBuilder::default()
            .with_premine_address(from.address())
            .ignite(&store)
            .unwrap();
        let genesis = {
            let bytes = store
                .get_cf(ColumnFamily::Hot, genesis_hash.as_bytes())
                .unwrap()
                .unwrap();
            Block::try_from_slice(&bytes).unwrap()
        };
        let premine_txid = genesis.transactions[0].tx_id();
        let mut tx = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: premine_txid,
                    index: 0,
                },
            }],
            vec![TxOut {
                value: Amount::from_whole(1).unwrap(),
                address: to,
            }],
            1,
        );
        sign_transaction(&mut tx, &from).unwrap();
        validate_mempool_tx(&store, &tx, &HashSet::new()).unwrap();

        let mut reserved = HashSet::new();
        reserved.insert(OutPoint {
            tx_id: premine_txid,
            index: 0,
        });
        assert!(matches!(
            validate_mempool_tx(&store, &tx, &reserved),
            Err(StateError::DoubleSpend(_))
        ));
    }

    #[test]
    fn validate_mempool_tx_rejects_coinbase_and_missing_utxo() {
        let store = StateStore::open_in_memory();
        GenesisBuilder::default().ignite(&store).unwrap();
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(1),
                address: Address::ZERO,
            }],
            0,
        );
        assert!(matches!(
            validate_mempool_tx(&store, &coinbase, &HashSet::new()),
            Err(StateError::InvalidTx(_))
        ));

        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let kp = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let mut missing = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: Hash::ZERO,
                    index: 0,
                },
            }],
            vec![TxOut {
                value: Amount::from_base_units(1),
                address: kp.address(),
            }],
            1,
        );
        sign_transaction(&mut missing, &kp).unwrap();
        assert!(matches!(
            validate_mempool_tx(&store, &missing, &HashSet::new()),
            Err(StateError::MissingUtxo(_))
        ));
    }

    #[test]
    fn coinbase_may_claim_emission_plus_transfer_fees() {
        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let from = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let to = derive_bip44(&seed, &Bip44Path::external(1))
            .unwrap()
            .address();
        let miner = Address([3u8; 20]);
        let genesis_hash = GenesisBuilder::default()
            .with_premine_address(from.address())
            .ignite(&store)
            .unwrap();
        let genesis = {
            let bytes = store
                .get_cf(ColumnFamily::Hot, genesis_hash.as_bytes())
                .unwrap()
                .unwrap();
            Block::try_from_slice(&bytes).unwrap()
        };
        let premine_txid = genesis.transactions[0].tx_id();
        let premine = Amount::from_whole(10_000_000).unwrap().as_base_units();
        let pay = Amount::from_whole(1).unwrap().as_base_units();
        let fee = 5u64;
        let mut transfer = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: premine_txid,
                    index: 0,
                },
            }],
            vec![
                TxOut {
                    value: Amount::from_base_units(pay),
                    address: to,
                },
                TxOut {
                    value: Amount::from_base_units(premine - pay - fee),
                    address: from.address(),
                },
            ],
            9,
        );
        sign_transaction(&mut transfer, &from).unwrap();
        assert_eq!(transfer_fee(&store, &transfer).unwrap(), fee);

        let emission = 100u64;
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(emission + fee),
                address: miner,
            }],
            0,
        );
        let txs = vec![coinbase, transfer];
        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis_hash],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Block::compute_tx_root(&txs),
            },
            transactions: txs,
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
        };
        apply_block(&store, &block, emission).unwrap();
        assert_eq!(
            balance_of(&store, &miner).unwrap().as_base_units(),
            emission + fee
        );
        assert_eq!(balance_of(&store, &to).unwrap().as_base_units(), pay);
    }

    #[test]
    fn package_fees_account_for_same_block_child() {
        // Parent tx spends premine; child tx spends the parent's change output in the SAME
        // block. Fee pre-calc must value the child's input from the in-block output, not
        // error with MissingUtxo.
        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let from = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let genesis_hash = GenesisBuilder::default()
            .with_premine_address(from.address())
            .ignite(&store)
            .unwrap();
        let genesis = {
            let bytes = store
                .get_cf(ColumnFamily::Hot, genesis_hash.as_bytes())
                .unwrap()
                .unwrap();
            Block::try_from_slice(&bytes).unwrap()
        };
        let premine_txid = genesis.transactions[0].tx_id();
        let premine = Amount::from_whole(10_000_000).unwrap().as_base_units();

        // Parent: spend premine, pay 2 back to self (change), fee = premine - 2.
        let parent_change = 200u64;
        let mut parent = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: premine_txid,
                    index: 0,
                },
            }],
            vec![TxOut {
                value: Amount::from_base_units(parent_change),
                address: from.address(),
            }],
            1,
        );
        sign_transaction(&mut parent, &from).unwrap();
        let parent_id = parent.tx_id();

        // Child: spend parent's output 0 (same block), pay 50 to self, fee = 150.
        let mut child = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: parent_id,
                    index: 0,
                },
            }],
            vec![TxOut {
                value: Amount::from_base_units(50),
                address: from.address(),
            }],
            2,
        );
        sign_transaction(&mut child, &from).unwrap();

        let txs = vec![parent, child];
        // Package-aware fee sum: parent fee (premine-200) + child fee (150).
        let fees = sum_transfer_fees(&store, &txs).unwrap();
        assert_eq!(fees, (premine - parent_change) + (parent_change - 50));

        // And the block applies end-to-end with a coinbase claiming those fees.
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(fees),
                address: Address([7u8; 20]),
            }],
            0,
        );
        let mut all = vec![coinbase];
        all.extend(txs);
        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis_hash],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Block::compute_tx_root(&all),
            },
            transactions: all,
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
        };
        apply_block(&store, &block, 0).unwrap();
        assert_eq!(
            balance_of(&store, &Address([7u8; 20]))
                .unwrap()
                .as_base_units(),
            fees
        );
    }

    #[test]
    fn write_batch_is_atomic() {
        let store = StateStore::open_in_memory();
        let mut batch = crate::WriteBatch::new();
        batch.put_cf(ColumnFamily::Meta, b"a", b"1");
        batch.put_cf(ColumnFamily::Meta, b"b", b"2");
        assert_eq!(batch.len(), 2);
        store.write_batch(batch).unwrap();
        assert_eq!(
            store.get_cf(ColumnFamily::Meta, b"a").unwrap(),
            Some(b"1".to_vec())
        );
        assert_eq!(
            store.get_cf(ColumnFamily::Meta, b"b").unwrap(),
            Some(b"2".to_vec())
        );

        let mut batch = crate::WriteBatch::new();
        batch.delete_cf(ColumnFamily::Meta, b"a");
        batch.put_cf(ColumnFamily::Meta, b"b", b"3");
        store.write_batch(batch).unwrap();
        assert_eq!(store.get_cf(ColumnFamily::Meta, b"a").unwrap(), None);
        assert_eq!(
            store.get_cf(ColumnFamily::Meta, b"b").unwrap(),
            Some(b"3".to_vec())
        );
    }

    #[test]
    fn rejects_oversized_coinbase() {
        let store = StateStore::open_in_memory();
        GenesisBuilder::default().ignite(&store).unwrap();
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(100),
                address: Address::ZERO,
            }],
            0,
        );
        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
                nonce: 0,
                tx_root: Block::compute_tx_root(std::slice::from_ref(&coinbase)),
            },
            transactions: vec![coinbase],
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
        };
        assert!(matches!(
            apply_block(&store, &block, 50),
            Err(StateError::Coinbase(_))
        ));
    }

    #[test]
    fn virtual_skips_spent_input_without_poisoning_sibling() {
        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let alice = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let bob = derive_bip44(&seed, &Bip44Path::external(1)).unwrap();
        let genesis = GenesisBuilder::default()
            .with_premine_address(alice.address())
            .ignite(&store)
            .unwrap();
        let mut premine_txid = Hash::ZERO;
        store
            .for_each_cf(ColumnFamily::Utxo, |key, _| {
                if key.len() == 36 {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(&key[..32]);
                    premine_txid = Hash(h);
                }
                Ok(())
            })
            .unwrap();
        let premine_op = OutPoint {
            tx_id: premine_txid,
            index: 0,
        };
        let premine = load_utxo(&store, &premine_op).unwrap();

        // First transfer spends premine → bob.
        let mut win = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: premine_op,
            }],
            vec![TxOut {
                value: premine.value,
                address: bob.address(),
            }],
            1,
        );
        sign_transaction(&mut win, &alice).unwrap();
        let r1 = apply_block_batched_virtual(
            &store,
            &Block {
                header: BlockHeader {
                    version: 1,
                    parents: vec![genesis],
                    timestamp_ms: 1,
                    bits: 0,
                    nonce: 0,
                    tx_root: Hash::ZERO,
                },
                transactions: vec![
                    Transaction::unsigned(
                        1,
                        vec![],
                        vec![TxOut {
                            value: Amount::from_base_units(1),
                            address: Address::ZERO,
                        }],
                        1,
                    ),
                    win.clone(),
                ],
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
            },
            1,
            None,
        )
        .unwrap();
        store.write_batch(r1.batch).unwrap();
        assert_eq!(r1.journal.subsidy, 1);
        assert!(r1.acceptance.statuses.iter().all(|s| s.is_accepted()));

        // Block with: (1) conflicting spend of already-spent premine (multi-input
        // with a still-live bob out as second input — must not reserve bob's out),
        // (2) valid spend of bob's new out.
        let bob_op = OutPoint {
            tx_id: win.tx_id(),
            index: 0,
        };
        let mut conflict = Transaction::unsigned(
            1,
            vec![
                TxIn {
                    previous_outpoint: premine_op, // spent
                },
                TxIn {
                    previous_outpoint: bob_op, // live — must not be poisoned by soft-skip
                },
            ],
            vec![TxOut {
                value: Amount::from_base_units(1),
                address: alice.address(),
            }],
            2,
        );
        sign_transaction(&mut conflict, &alice).unwrap();

        let mut ok_spend = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: bob_op,
            }],
            vec![TxOut {
                value: premine.value,
                address: alice.address(),
            }],
            3,
        );
        sign_transaction(&mut ok_spend, &bob).unwrap();

        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 2,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: vec![
                Transaction::unsigned(
                    1,
                    vec![],
                    vec![TxOut {
                        value: Amount::from_base_units(1),
                        address: Address::ZERO,
                    }],
                    2,
                ),
                conflict,
                ok_spend,
            ],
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
        };
        let result = apply_block_batched_virtual(&store, &block, 1, None).unwrap();
        store.write_batch(result.batch).unwrap();
        assert!(
            result.journal.created.iter().any(|op| op.index == 0),
            "valid bob→alice spend must apply after soft-skip"
        );
        assert_eq!(
            result.acceptance.statuses[1],
            TransactionAcceptance::ConflictLost
        );
        assert_eq!(
            result.acceptance.statuses[2],
            TransactionAcceptance::Accepted
        );
        assert_eq!(
            balance_of(&store, &alice.address())
                .unwrap()
                .as_base_units(),
            premine.value.as_base_units()
        );
    }

    #[test]
    fn virtual_rejects_insufficient_funds() {
        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let alice = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let genesis = GenesisBuilder::default()
            .with_premine_address(alice.address())
            .ignite(&store)
            .unwrap();
        let mut premine_txid = Hash::ZERO;
        store
            .for_each_cf(ColumnFamily::Utxo, |key, _| {
                if key.len() == 36 {
                    let mut h = [0u8; 32];
                    h.copy_from_slice(&key[..32]);
                    premine_txid = Hash(h);
                }
                Ok(())
            })
            .unwrap();
        let premine = load_utxo(
            &store,
            &OutPoint {
                tx_id: premine_txid,
                index: 0,
            },
        )
        .unwrap();
        let mut bad = Transaction::unsigned(
            1,
            vec![TxIn {
                previous_outpoint: OutPoint {
                    tx_id: premine_txid,
                    index: 0,
                },
            }],
            vec![TxOut {
                value: Amount::from_base_units(premine.value.as_base_units().saturating_add(1)),
                address: alice.address(),
            }],
            9,
        );
        sign_transaction(&mut bad, &alice).unwrap();
        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: vec![
                Transaction::unsigned(
                    1,
                    vec![],
                    vec![TxOut {
                        value: Amount::from_base_units(1),
                        address: Address::ZERO,
                    }],
                    1,
                ),
                bad,
            ],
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
        };
        assert!(matches!(
            apply_block_batched_virtual(&store, &block, 1, None),
            Err(StateError::InvalidTx(_))
        ));
    }

    #[test]
    fn account_transfer_fee_credits_reward_pool_on_accept() {
        use crate::{
            accounts::{credit_account_into, load_account},
            staking::load_reward_pool,
        };
        use agora_crypto::sign_account_transfer_bound;
        use agora_types::{AccountTransfer, NativeAssetId};

        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let alice = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let bob = derive_bip44(&seed, &Bip44Path::external(1)).unwrap();
        let genesis_hash = GenesisBuilder::default()
            .with_premine_address(alice.address())
            .ignite(&store)
            .unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis: genesis_hash,
            data_availability_network_fingerprint: None,
        };

        let mut batch = WriteBatch::new();
        credit_account_into(
            &mut batch,
            &store,
            NativeAssetId::OVL,
            &alice.address(),
            Amount::from_base_units(1_000),
        )
        .unwrap();
        store.write_batch(batch).unwrap();

        let mut transfer = AccountTransfer::unsigned_with_fee(
            NativeAssetId::OVL,
            alice.address(),
            bob.address(),
            Amount::from_base_units(100),
            Amount::from_base_units(7),
            0,
        );
        sign_account_transfer_bound(&mut transfer, &alice, &auth.chain_id, &auth.genesis).unwrap();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let txs = vec![coinbase];
        let block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis_hash],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: txs,
            account_transfers: vec![transfer],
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
        };
        let mut block = block;
        block.header.tx_root = block.compute_body_root();

        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            result.acceptance.account_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &alice.address())
                .unwrap()
                .balance,
            893
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &bob.address())
                .unwrap()
                .balance,
            100
        );
        assert_eq!(load_reward_pool(&store, NativeAssetId::OVL).unwrap(), 7);
    }

    #[test]
    fn ovl_execution_accepts_credits_fee_and_reverts() {
        use crate::{
            accounts::{credit_account_into, load_account},
            execution::OVL_INTRINSIC_GAS,
            staking::load_reward_pool,
        };
        use agora_crypto::sign_ovl_execution_bound;
        use agora_types::{NativeAssetId, OvlExecutionTx};

        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let alice = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let bob = derive_bip44(&seed, &Bip44Path::external(1)).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let mut funding = WriteBatch::new();
        credit_account_into(
            &mut funding,
            &store,
            NativeAssetId::OVL,
            &alice.address(),
            Amount::from_base_units(50_000),
        )
        .unwrap();
        store.write_batch(funding).unwrap();

        let mut execution = OvlExecutionTx::unsigned(
            alice.address(),
            bob.address(),
            Amount::from_base_units(1_000),
            OVL_INTRINSIC_GAS,
            1,
            0,
            vec![],
        );
        sign_ovl_execution_bound(&mut execution, &alice, &auth.chain_id, &auth.genesis).unwrap();
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            3,
        );
        let mut block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 3,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: vec![coinbase],
            account_transfers: vec![],
            stake_ops: vec![],
            ovl_executions: vec![execution],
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
        };
        block.header.tx_root = block.compute_body_root();

        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        let journal = result.journal.clone();
        assert_eq!(
            result.acceptance.execution_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &alice.address())
                .unwrap()
                .balance,
            28_000
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &bob.address())
                .unwrap()
                .balance,
            1_000
        );
        assert_eq!(
            load_reward_pool(&store, NativeAssetId::OVL).unwrap(),
            OVL_INTRINSIC_GAS
        );

        store
            .write_batch(revert_journal_batched(&journal).unwrap())
            .unwrap();
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &alice.address())
                .unwrap()
                .balance,
            50_000
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &bob.address())
                .unwrap()
                .balance,
            0
        );
        assert_eq!(load_reward_pool(&store, NativeAssetId::OVL).unwrap(), 0);
    }

    #[test]
    fn drc_payment_accepts_emits_outbox_and_reverts() {
        use crate::{
            accounts::{credit_account_into, load_account},
            payments::{
                drc_payment_root, load_drc_outbox_event, load_drc_payment_by_invoice,
                load_drc_payment_receipt,
            },
            staking::load_reward_pool,
            supply::{load_burned_supply, native_supply_root, put_issued_supply_into},
        };
        use agora_crypto::sign_drc_payment_bound;
        use agora_types::{DrcPaymentTx, NativeAssetId};

        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let alice = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let merchant = derive_bip44(&seed, &Bip44Path::external(1)).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let mut funding = WriteBatch::new();
        credit_account_into(
            &mut funding,
            &store,
            NativeAssetId::DRC,
            &alice.address(),
            Amount::from_base_units(1_000),
        )
        .unwrap();
        put_issued_supply_into(&mut funding, NativeAssetId::DRC, 1_000);
        store.write_batch(funding).unwrap();

        let mut payment = DrcPaymentTx::unsigned_v2(
            alice.address(),
            merchant.address(),
            Amount::from_base_units(400),
            Amount::from_base_units(7),
            42,
            Some(84),
            Hash([9; 32]),
            0,
        );
        sign_drc_payment_bound(&mut payment, &alice, &auth.chain_id, &auth.genesis).unwrap();
        let payment_id = payment.payment_id();
        let payment_root_before = drc_payment_root(&store).unwrap();
        let supply_root_before = native_supply_root(&store).unwrap();
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            4,
        );
        let mut block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 4,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: vec![coinbase],
            account_transfers: vec![],
            stake_ops: vec![],
            ovl_executions: vec![],
            drc_payments: vec![payment],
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
        };
        block.header.tx_root = block.compute_body_root();

        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        let journal = result.journal.clone();
        assert_eq!(
            result.acceptance.payment_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &alice.address())
                .unwrap()
                .balance,
            593
        );
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &merchant.address())
                .unwrap()
                .balance,
            400
        );
        assert_eq!(load_reward_pool(&store, NativeAssetId::DRC).unwrap(), 0);
        assert_eq!(load_burned_supply(&store, NativeAssetId::DRC).unwrap(), 7);
        assert_ne!(native_supply_root(&store).unwrap(), supply_root_before);
        let outbox = load_drc_outbox_event(&store, &payment_id).unwrap().unwrap();
        assert_eq!(outbox.source_tag, Some(84));
        assert_eq!(outbox.destination_tag, Some(42));
        let receipt = load_drc_payment_receipt(&store, &payment_id)
            .unwrap()
            .unwrap();
        assert_eq!(receipt.requested_amount, Amount::from_base_units(400));
        assert_eq!(receipt.delivered_amount, receipt.requested_amount);
        assert_eq!(receipt.source_tag, Some(84));
        assert_eq!(receipt.destination_tag, Some(42));
        assert_eq!(
            load_drc_payment_by_invoice(&store, &merchant.address(), &Hash([9; 32]))
                .unwrap()
                .unwrap(),
            receipt
        );
        assert_ne!(drc_payment_root(&store).unwrap(), payment_root_before);

        store
            .write_batch(revert_journal_batched(&journal).unwrap())
            .unwrap();
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &alice.address())
                .unwrap()
                .balance,
            1_000
        );
        assert_eq!(load_reward_pool(&store, NativeAssetId::DRC).unwrap(), 0);
        assert_eq!(load_burned_supply(&store, NativeAssetId::DRC).unwrap(), 0);
        assert_eq!(native_supply_root(&store).unwrap(), supply_root_before);
        assert!(load_drc_outbox_event(&store, &payment_id)
            .unwrap()
            .is_none());
        assert!(load_drc_payment_receipt(&store, &payment_id)
            .unwrap()
            .is_none());
        assert!(
            load_drc_payment_by_invoice(&store, &merchant.address(), &Hash([9; 32]))
                .unwrap()
                .is_none()
        );
        assert_eq!(drc_payment_root(&store).unwrap(), payment_root_before);
    }

    #[test]
    fn drc_policy_precedes_payments_and_reorg_restores_policy() {
        use crate::{
            accounts::{credit_account_into, load_account},
            drc_policy::load_drc_account_policy,
            staking::load_reward_pool,
            supply::{load_burned_supply, put_issued_supply_into},
        };
        use agora_crypto::{sign_drc_account_policy_bound, sign_drc_payment_bound};
        use agora_types::{DrcAccountPolicyTx, DrcPaymentTx, NativeAssetId};

        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let alice = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let merchant = derive_bip44(&seed, &Bip44Path::external(1)).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let mut funding = WriteBatch::new();
        for (owner, amount) in [(&alice, 1_000), (&merchant, 10)] {
            credit_account_into(
                &mut funding,
                &store,
                NativeAssetId::DRC,
                &owner.address(),
                Amount::from_base_units(amount),
            )
            .unwrap();
        }
        put_issued_supply_into(&mut funding, NativeAssetId::DRC, 1_010);
        store.write_batch(funding).unwrap();

        let merchant_nonce = load_account(&store, NativeAssetId::DRC, &merchant.address())
            .unwrap()
            .nonce;

        let mut set = DrcAccountPolicyTx::set_require_destination_tag(
            merchant.address(),
            Amount::from_base_units(1),
            merchant_nonce,
        );
        sign_drc_account_policy_bound(&mut set, &merchant, &auth.chain_id, &auth.genesis).unwrap();
        let mut missing = DrcPaymentTx::unsigned_v3(
            alice.address(),
            merchant.address(),
            Amount::from_base_units(10),
            Amount::from_base_units(1),
            None,
            None,
            Hash::ZERO,
            0,
        );
        sign_drc_payment_bound(&mut missing, &alice, &auth.chain_id, &auth.genesis).unwrap();
        let mut shared_nonce_conflict = DrcPaymentTx::unsigned_v3(
            merchant.address(),
            alice.address(),
            Amount::from_base_units(1),
            Amount::ZERO,
            None,
            None,
            Hash::ZERO,
            merchant_nonce,
        );
        sign_drc_payment_bound(
            &mut shared_nonce_conflict,
            &merchant,
            &auth.chain_id,
            &auth.genesis,
        )
        .unwrap();
        let mut set_block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 10,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![Transaction::unsigned(
                1,
                vec![],
                vec![TxOut {
                    value: Amount::ZERO,
                    address: Address::ZERO,
                }],
                10,
            )],
        );
        set_block.drc_account_policies = vec![set];
        set_block.drc_payments = vec![missing, shared_nonce_conflict];
        set_block.header.tx_root = set_block.compute_body_root();

        let set_result = apply_block_batched_virtual(&store, &set_block, 0, Some(&auth)).unwrap();
        assert_eq!(
            set_result.acceptance.drc_policy_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            set_result.acceptance.payment_statuses,
            vec![
                TransactionAcceptance::ConflictLost,
                TransactionAcceptance::ConflictLost,
            ]
        );
        let set_journal = set_result.journal.clone();
        store.write_batch(set_result.batch).unwrap();
        assert!(
            load_drc_account_policy(&store, &merchant.address())
                .unwrap()
                .require_destination_tag
        );
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &alice.address())
                .unwrap()
                .balance,
            1_000
        );
        assert_eq!(load_reward_pool(&store, NativeAssetId::DRC).unwrap(), 0);
        assert_eq!(load_burned_supply(&store, NativeAssetId::DRC).unwrap(), 1);

        let mut clear = DrcAccountPolicyTx::clear_require_destination_tag(
            merchant.address(),
            Amount::from_base_units(1),
            1,
        );
        sign_drc_account_policy_bound(&mut clear, &merchant, &auth.chain_id, &auth.genesis)
            .unwrap();
        let mut untagged = DrcPaymentTx::unsigned_v3(
            alice.address(),
            merchant.address(),
            Amount::from_base_units(10),
            Amount::from_base_units(1),
            None,
            None,
            Hash::ZERO,
            0,
        );
        sign_drc_payment_bound(&mut untagged, &alice, &auth.chain_id, &auth.genesis).unwrap();
        let mut clear_block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![set_block.id()],
                timestamp_ms: 11,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![Transaction::unsigned(
                1,
                vec![],
                vec![TxOut {
                    value: Amount::ZERO,
                    address: Address::ZERO,
                }],
                11,
            )],
        );
        clear_block.drc_account_policies = vec![clear];
        clear_block.drc_payments = vec![untagged];
        clear_block.header.tx_root = clear_block.compute_body_root();

        let clear_result =
            apply_block_batched_virtual(&store, &clear_block, 0, Some(&auth)).unwrap();
        assert_eq!(
            clear_result.acceptance.drc_policy_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            clear_result.acceptance.payment_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        let clear_journal = clear_result.journal.clone();
        store.write_batch(clear_result.batch).unwrap();
        assert!(
            !load_drc_account_policy(&store, &merchant.address())
                .unwrap()
                .require_destination_tag
        );
        assert_eq!(load_burned_supply(&store, NativeAssetId::DRC).unwrap(), 3);

        store
            .write_batch(revert_journal_batched(&clear_journal).unwrap())
            .unwrap();
        assert!(
            load_drc_account_policy(&store, &merchant.address())
                .unwrap()
                .require_destination_tag
        );
        assert_eq!(load_burned_supply(&store, NativeAssetId::DRC).unwrap(), 1);
        store
            .write_batch(revert_journal_batched(&set_journal).unwrap())
            .unwrap();
        assert!(
            !load_drc_account_policy(&store, &merchant.address())
                .unwrap()
                .require_destination_tag
        );
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &merchant.address())
                .unwrap()
                .balance,
            10
        );
        assert_eq!(load_reward_pool(&store, NativeAssetId::DRC).unwrap(), 0);
        assert_eq!(load_burned_supply(&store, NativeAssetId::DRC).unwrap(), 0);
    }

    #[test]
    fn drc_deposit_auth_same_block_order_shared_nonce_and_reorg_are_deterministic() {
        use crate::{
            accounts::{credit_account_into, load_account},
            drc_deposit_preauth::load_drc_deposit_preauth,
            drc_policy::load_drc_account_policy,
            staking::load_reward_pool,
            supply::put_issued_supply_into,
        };
        use agora_crypto::{
            sign_drc_account_policy_bound, sign_drc_deposit_preauth_bound, sign_drc_payment_bound,
        };
        use agora_types::{DrcAccountPolicyTx, DrcDepositPreauthTx, DrcPaymentTx, NativeAssetId};

        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let source = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let owner = derive_bip44(&seed, &Bip44Path::external(1)).unwrap();
        let outsider = derive_bip44(&seed, &Bip44Path::external(2)).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let mut funding = WriteBatch::new();
        for account in [&source, &owner, &outsider] {
            credit_account_into(
                &mut funding,
                &store,
                NativeAssetId::DRC,
                &account.address(),
                Amount::from_base_units(100),
            )
            .unwrap();
        }
        put_issued_supply_into(&mut funding, NativeAssetId::DRC, 300);
        store.write_batch(funding).unwrap();

        // A record may be granted while DepositAuth is off and remains dormant.
        let mut dormant_grant =
            DrcDepositPreauthTx::authorize(owner.address(), source.address(), Amount::ZERO, 0);
        sign_drc_deposit_preauth_bound(&mut dormant_grant, &owner, &auth.chain_id, &auth.genesis)
            .unwrap();
        let mut batch = WriteBatch::new();
        let mut journal = AccountJournal::default();
        apply_drc_deposit_preauth(&store, &dormant_grant, &auth, &mut batch, &mut journal).unwrap();
        store.write_batch(batch).unwrap();
        crate::reindex_drc_ledger_objects(&store).unwrap();

        let mut enable = DrcAccountPolicyTx::set_deposit_auth_required(
            owner.address(),
            Amount::from_base_units(1),
            1,
        );
        sign_drc_account_policy_bound(&mut enable, &owner, &auth.chain_id, &auth.genesis).unwrap();
        let mut first_payment = DrcPaymentTx::unsigned_v3(
            source.address(),
            owner.address(),
            Amount::from_base_units(10),
            Amount::from_base_units(1),
            None,
            None,
            Hash::ZERO,
            0,
        );
        sign_drc_payment_bound(&mut first_payment, &source, &auth.chain_id, &auth.genesis).unwrap();
        let mut enable_block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 20,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![Transaction::unsigned(
                1,
                vec![],
                vec![TxOut {
                    value: Amount::ZERO,
                    address: Address::ZERO,
                }],
                20,
            )],
        );
        enable_block.drc_account_policies = vec![enable];
        enable_block.drc_payments = vec![first_payment];
        enable_block.header.tx_root = enable_block.compute_body_root();
        let enabled = apply_block_batched_virtual(&store, &enable_block, 0, Some(&auth)).unwrap();
        assert_eq!(
            enabled.acceptance.drc_policy_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            enabled.acceptance.payment_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        store.write_batch(enabled.batch).unwrap();
        assert!(
            load_drc_account_policy(&store, &owner.address())
                .unwrap()
                .deposit_auth_required
        );

        // Revoke precedes payment, so the otherwise-valid canonical record is
        // unavailable when the payment lane runs.
        let mut revoke = DrcDepositPreauthTx::unauthorize(
            owner.address(),
            source.address(),
            Amount::from_base_units(1),
            2,
        );
        sign_drc_deposit_preauth_bound(&mut revoke, &owner, &auth.chain_id, &auth.genesis).unwrap();
        let mut second_payment = DrcPaymentTx::unsigned_v3(
            source.address(),
            owner.address(),
            Amount::from_base_units(10),
            Amount::from_base_units(1),
            None,
            None,
            Hash::ZERO,
            1,
        );
        sign_drc_payment_bound(&mut second_payment, &source, &auth.chain_id, &auth.genesis)
            .unwrap();
        let mut revoke_block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![enable_block.id()],
                timestamp_ms: 21,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![Transaction::unsigned(
                1,
                vec![],
                vec![TxOut {
                    value: Amount::ZERO,
                    address: Address::ZERO,
                }],
                21,
            )],
        );
        revoke_block.drc_deposit_preauths = vec![revoke];
        revoke_block.drc_payments = vec![second_payment.clone()];
        revoke_block.header.tx_root = revoke_block.compute_body_root();
        let revoked = apply_block_batched_virtual(&store, &revoke_block, 0, Some(&auth)).unwrap();
        assert_eq!(
            revoked.acceptance.drc_deposit_preauth_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            revoked.acceptance.payment_statuses,
            vec![TransactionAcceptance::ConflictLost]
        );
        store.write_batch(revoked.batch).unwrap();
        assert!(!load_drc_deposit_preauth(&store, &owner.address(), &source.address()).unwrap());

        // Grant precedes payment. Reverting its journal restores balances,
        // reward pool, nonce, record absence, and the complete state root.
        let root_before_grant = crate::compose_trident_state_root(&store, &Hash([4; 32])).unwrap();
        let source_before = load_account(&store, NativeAssetId::DRC, &source.address()).unwrap();
        let owner_before = load_account(&store, NativeAssetId::DRC, &owner.address()).unwrap();
        let pool_before = load_reward_pool(&store, NativeAssetId::DRC).unwrap();
        let mut grant = DrcDepositPreauthTx::authorize(
            owner.address(),
            source.address(),
            Amount::from_base_units(2),
            3,
        );
        sign_drc_deposit_preauth_bound(&mut grant, &owner, &auth.chain_id, &auth.genesis).unwrap();
        let mut grant_block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![revoke_block.id()],
                timestamp_ms: 22,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![Transaction::unsigned(
                1,
                vec![],
                vec![TxOut {
                    value: Amount::ZERO,
                    address: Address::ZERO,
                }],
                22,
            )],
        );
        grant_block.drc_deposit_preauths = vec![grant];
        grant_block.drc_payments = vec![second_payment];
        grant_block.header.tx_root = grant_block.compute_body_root();
        let granted = apply_block_batched_virtual(&store, &grant_block, 0, Some(&auth)).unwrap();
        assert_eq!(
            granted.acceptance.drc_deposit_preauth_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            granted.acceptance.payment_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        let grant_journal = granted.journal.clone();
        store.write_batch(granted.batch).unwrap();
        assert_ne!(
            crate::compose_trident_state_root(&store, &Hash([4; 32])).unwrap(),
            root_before_grant
        );
        store
            .write_batch(revert_journal_batched(&grant_journal).unwrap())
            .unwrap();
        assert_eq!(
            crate::compose_trident_state_root(&store, &Hash([4; 32])).unwrap(),
            root_before_grant
        );
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &source.address()).unwrap(),
            source_before
        );
        assert_eq!(
            load_account(&store, NativeAssetId::DRC, &owner.address()).unwrap(),
            owner_before
        );
        assert_eq!(
            load_reward_pool(&store, NativeAssetId::DRC).unwrap(),
            pool_before
        );
        assert!(!load_drc_deposit_preauth(&store, &owner.address(), &source.address()).unwrap());

        // Disable precedes payments, so a source with no record is accepted.
        let mut disable = DrcAccountPolicyTx::clear_deposit_auth_required(
            owner.address(),
            Amount::from_base_units(1),
            3,
        );
        sign_drc_account_policy_bound(&mut disable, &owner, &auth.chain_id, &auth.genesis).unwrap();
        let mut outsider_payment = DrcPaymentTx::unsigned_v3(
            outsider.address(),
            owner.address(),
            Amount::from_base_units(10),
            Amount::from_base_units(1),
            None,
            None,
            Hash::ZERO,
            0,
        );
        sign_drc_payment_bound(
            &mut outsider_payment,
            &outsider,
            &auth.chain_id,
            &auth.genesis,
        )
        .unwrap();
        let mut disable_block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![revoke_block.id()],
                timestamp_ms: 23,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![Transaction::unsigned(
                1,
                vec![],
                vec![TxOut {
                    value: Amount::ZERO,
                    address: Address::ZERO,
                }],
                23,
            )],
        );
        disable_block.drc_account_policies = vec![disable];
        disable_block.drc_payments = vec![outsider_payment];
        disable_block.header.tx_root = disable_block.compute_body_root();
        let disabled = apply_block_batched_virtual(&store, &disable_block, 0, Some(&auth)).unwrap();
        assert_eq!(
            disabled.acceptance.drc_policy_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        assert_eq!(
            disabled.acceptance.payment_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        store.write_batch(disabled.batch).unwrap();
        assert!(
            !load_drc_account_policy(&store, &owner.address())
                .unwrap()
                .deposit_auth_required
        );
    }

    #[test]
    fn stake_op_in_block_body_bonds_validator() {
        use crate::{
            accounts::{credit_account_into, load_account},
            staking::{load_validator, StakingParams},
        };
        use agora_crypto::sign_stake_tx_bound;
        use agora_types::{NativeAssetId, SignedStakeTx};

        let store = StateStore::open_in_memory();
        let seed = seed_from_mnemonic(PHRASE, "").unwrap();
        let op = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        let genesis_hash = GenesisBuilder::default()
            .with_premine_address(op.address())
            .ignite(&store)
            .unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis: genesis_hash,
            data_availability_network_fingerprint: None,
        };
        let params = StakingParams::ovl_default();
        let bond = params.min_self_bond;

        let mut batch = WriteBatch::new();
        credit_account_into(
            &mut batch,
            &store,
            NativeAssetId::OVL,
            &op.address(),
            Amount::from_base_units(bond * 2),
        )
        .unwrap();
        store.write_batch(batch).unwrap();

        let mut stake = SignedStakeTx::unsigned_bond(
            NativeAssetId::OVL,
            op.address(),
            bond,
            op.public_key_bytes().to_vec(),
            op.address(),
            0,
            0,
        );
        sign_stake_tx_bound(&mut stake, &op, &auth.chain_id, &auth.genesis).unwrap();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            2,
        );
        let mut block = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis_hash],
                timestamp_ms: 2,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            transactions: vec![coinbase],
            account_transfers: vec![],
            stake_ops: vec![stake],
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
        };
        block.header.tx_root = block.compute_body_root();

        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            result.acceptance.stake_statuses,
            vec![TransactionAcceptance::Accepted]
        );
        let val = load_validator(&store, NativeAssetId::OVL, &op.address())
            .unwrap()
            .expect("bonded");
        assert_eq!(val.self_bond, bond);
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &op.address())
                .unwrap()
                .balance,
            bond
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &op.address())
                .unwrap()
                .nonce,
            1
        );
    }

    #[test]
    fn multi_lane_body_root_differs_from_tx_merkle() {
        use agora_types::{AccountTransfer, NativeAssetId};
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            0,
        );
        let txs = vec![coinbase];
        let utxo_only = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
                nonce: 0,
                tx_root: Block::compute_tx_root(&txs),
            },
            txs.clone(),
        );
        assert_eq!(utxo_only.compute_body_root(), Block::compute_tx_root(&txs));

        let mut multi = utxo_only.clone();
        multi.account_transfers.push(AccountTransfer::unsigned(
            NativeAssetId::OVL,
            Address::ZERO,
            Address([1u8; 20]),
            Amount::from_base_units(1),
            0,
        ));
        assert_ne!(multi.compute_body_root(), Block::compute_tx_root(&txs));
    }

    #[test]
    fn pre_payment_journal_migrates_with_empty_payment_meta() {
        let bytes = borsh::to_vec(&(
            Vec::<(OutPoint, TxOut)>::new(),
            Vec::<OutPoint>::new(),
            1u64,
            2u64,
            3u64,
            Vec::<(NativeAssetId, Address, AccountState)>::new(),
            Vec::<(Vec<u8>, Option<Vec<u8>>)>::new(),
        ))
        .unwrap();
        let journal = UtxoJournal::from_bytes(&bytes).unwrap();
        assert_eq!(journal.fees, 1);
        assert_eq!(journal.subsidy, 2);
        assert!(journal.payment_meta_before.is_empty());
        assert!(journal.data_availability_meta_before.is_empty());
    }

    #[test]
    fn data_commitment_lane_orders_duplicates_and_reverts_atomically() {
        use crate::{
            data_availability_root, load_burned_supply, load_data_commitment,
            load_data_commitment_nonce,
        };

        let store = StateStore::open_in_memory();
        let keypair = KeyPair::from_secret_bytes(&[7; 32]).unwrap();
        let genesis = GenesisBuilder::default()
            .with_premine_address(keypair.address())
            .ignite(&store)
            .unwrap();
        let fingerprint = Hash([9; 32]);
        let context = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: Some(fingerprint),
        };
        let first = signed_data_commitment(&keypair, 4, 0, 11, &genesis, &fingerprint);
        let conflict = signed_data_commitment(&keypair, 4, 1, 12, &genesis, &fingerprint);
        let root_before = data_availability_root(&store).unwrap();
        let burned_before = load_burned_supply(&store, NativeAssetId::TLT).unwrap();
        let balance_before = balance_of(&store, &keypair.address()).unwrap();
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.data_commitments = vec![first.clone(), first.clone(), conflict];
        block.header.tx_root = block.compute_body_root();

        let result = apply_block_batched_virtual(&store, &block, 0, Some(&context)).unwrap();
        assert_eq!(
            result.acceptance.data_commitment_statuses,
            vec![
                TransactionAcceptance::Accepted,
                TransactionAcceptance::ExactDuplicate,
                TransactionAcceptance::ConflictLost,
            ]
        );
        assert!(load_data_commitment(&store, first.commitment.source, 4)
            .unwrap()
            .is_none());
        let journal = result.journal;
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            load_data_commitment_nonce(&store, &keypair.address()).unwrap(),
            1
        );
        assert_eq!(
            load_data_commitment(&store, first.commitment.source, 4)
                .unwrap()
                .unwrap()
                .authorization,
            first
        );
        assert_ne!(data_availability_root(&store).unwrap(), root_before);
        assert_eq!(
            load_burned_supply(&store, NativeAssetId::TLT).unwrap(),
            burned_before + DA_INCLUSION_FEE_TLT
        );
        assert_eq!(
            balance_of(&store, &keypair.address())
                .unwrap()
                .as_base_units(),
            balance_before.as_base_units() - DA_INCLUSION_FEE_TLT
        );

        store
            .write_batch(revert_journal_batched(&journal).unwrap())
            .unwrap();
        assert_eq!(data_availability_root(&store).unwrap(), root_before);
        assert_eq!(
            load_data_commitment_nonce(&store, &keypair.address()).unwrap(),
            0
        );
        assert_eq!(
            load_burned_supply(&store, NativeAssetId::TLT).unwrap(),
            burned_before
        );
        assert_eq!(
            balance_of(&store, &keypair.address()).unwrap(),
            balance_before
        );
    }

    #[test]
    fn data_commitment_lane_fails_closed_and_discards_partial_batch() {
        use crate::load_data_commitment;

        let store = StateStore::open_in_memory();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let keypair = KeyPair::from_secret_bytes(&[7; 32]).unwrap();
        let fingerprint = Hash([9; 32]);
        let valid = signed_data_commitment(&keypair, 4, 0, 11, &genesis, &fingerprint);
        let mut invalid = signed_data_commitment(&keypair, 5, 1, 12, &genesis, &fingerprint);
        invalid.signature[0] ^= 1;
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.data_commitments = vec![valid.clone(), invalid];
        block.header.tx_root = block.compute_body_root();

        let disabled = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let disabled_err = apply_block_batched_virtual(&store, &block, 0, Some(&disabled))
            .err()
            .expect("disabled DA lane must reject");
        assert!(disabled_err.to_string().contains("DA network fingerprint"));

        let unfunded = TxAuthContext {
            chain_id: disabled.chain_id.clone(),
            genesis: disabled.genesis,
            data_availability_network_fingerprint: Some(fingerprint),
        };
        let unfunded_err = apply_block_batched_virtual(&store, &block, 0, Some(&unfunded))
            .err()
            .expect("unfunded DA operator must reject");
        assert!(unfunded_err.to_string().contains("insufficient TLT"));

        let enabled = TxAuthContext {
            chain_id: disabled.chain_id.clone(),
            genesis: disabled.genesis,
            data_availability_network_fingerprint: Some(fingerprint),
        };
        assert!(apply_block_batched_virtual(&store, &block, 0, Some(&enabled)).is_err());
        assert!(load_data_commitment(&store, valid.commitment.source, 4)
            .unwrap()
            .is_none());
    }

    #[test]
    fn data_commitment_invalid_auth_discards_funded_partial_batch() {
        use crate::load_data_commitment;

        let store = StateStore::open_in_memory();
        let keypair = KeyPair::from_secret_bytes(&[7; 32]).unwrap();
        let genesis = GenesisBuilder::default()
            .with_premine_address(keypair.address())
            .ignite(&store)
            .unwrap();
        let fingerprint = Hash([9; 32]);
        let valid = signed_data_commitment(&keypair, 4, 0, 11, &genesis, &fingerprint);
        let mut invalid = signed_data_commitment(&keypair, 5, 1, 12, &genesis, &fingerprint);
        invalid.signature[0] ^= 1;
        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.data_commitments = vec![valid.clone(), invalid];
        block.header.tx_root = block.compute_body_root();
        let enabled = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: Some(fingerprint),
        };
        assert!(apply_block_batched_virtual(&store, &block, 0, Some(&enabled)).is_err());
        assert!(load_data_commitment(&store, valid.commitment.source, 4)
            .unwrap()
            .is_none());
        assert_eq!(
            balance_of(&store, &keypair.address())
                .unwrap()
                .as_base_units(),
            Amount::from_whole(10_000_000).unwrap().as_base_units()
        );
    }

    #[test]
    fn signed_passport_lane_applies_and_reverts() {
        use crate::{
            canonical_community_root, load_canonical_community_summary, load_passport_attestation,
            load_passport_issuer_nonce, register_hub_into,
        };
        use agora_crypto::sign_passport_attestation_bound;
        use agora_governance::{HubAccreditationStatus, HubRecord};
        use agora_types::{PassportAttestation, PassportCategory};

        let store = StateStore::open_in_memory();
        let issuer = KeyPair::from_secret_bytes(&[11; 32]).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let hub = HubRecord {
            id: Hash([1; 32]),
            public_name: "Agora Hub 1".into(),
            classification: "Geographic".into(),
            charter_hash: Hash([2; 32]),
            coordinators: vec![issuer.address()],
            treasury_multisig: Address([3; 20]),
            election_term_epochs: 12,
            reporting_interval_epochs: 3,
            coi_disclosure_root: Hash([4; 32]),
            deliverables_root: Hash([5; 32]),
            accreditation_proposal_id: 1,
            status: HubAccreditationStatus::Active,
        };
        let mut hub_batch = WriteBatch::new();
        register_hub_into(&mut hub_batch, &store, &hub).unwrap();
        store.write_batch(hub_batch).unwrap();
        let root_before = canonical_community_root(&store).unwrap();
        let summary_before = load_canonical_community_summary(&store).unwrap();

        let mut attestation = PassportAttestation::unsigned(
            issuer.address(),
            Address([7; 20]),
            PassportCategory::CommunitySupport,
            Hash([3; 32]),
            Hash([4; 32]),
            10,
            Some(20),
            0,
        );
        sign_passport_attestation_bound(&mut attestation, &issuer, &auth.chain_id, &auth.genesis)
            .unwrap();
        let id = attestation.attestation_id();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.passport_attestations = vec![attestation.clone()];
        block.header.tx_root = block.compute_body_root();

        let missing_hub_store = StateStore::open_in_memory();
        GenesisBuilder::default()
            .ignite(&missing_hub_store)
            .unwrap();
        assert!(apply_block_batched_with_auth(&missing_hub_store, &block, 0, Some(&auth)).is_err());

        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            load_passport_attestation(&store, &id).unwrap().unwrap(),
            attestation
        );
        assert_eq!(
            load_passport_issuer_nonce(&store, &issuer.address()).unwrap(),
            1
        );
        let summary = load_canonical_community_summary(&store).unwrap();
        assert_eq!(summary.hub_count, 1);
        assert_eq!(summary.passport_count, 1);
        assert_ne!(canonical_community_root(&store).unwrap(), root_before);

        store
            .write_batch(revert_journal_batched(&result.journal).unwrap())
            .unwrap();
        assert!(load_passport_attestation(&store, &id).unwrap().is_none());
        assert_eq!(
            load_passport_issuer_nonce(&store, &issuer.address()).unwrap(),
            0
        );
        assert_eq!(
            load_canonical_community_summary(&store).unwrap(),
            summary_before
        );
        assert_eq!(canonical_community_root(&store).unwrap(), root_before);
    }

    #[test]
    fn signed_hub_grant_mission_lanes_apply_and_revert() {
        use crate::{
            canonical_community_root, load_canonical_community_summary, load_grant_registration,
            load_hub_coordinator_nonce, load_hub_registration, load_mission_registration,
        };
        use agora_crypto::{
            sign_grant_registration_bound, sign_hub_registration_bound,
            sign_mission_registration_bound,
        };
        use agora_types::{
            CommunityGrantKind, GrantRegistration, HubRegistration, MissionRegistration, TreasuryId,
        };

        let store = StateStore::open_in_memory();
        let coordinator = KeyPair::from_secret_bytes(&[12; 32]).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let mut hub = HubRegistration::unsigned(
            "Agora Hub 2".into(),
            "Geographic".into(),
            Hash([2; 32]),
            vec![coordinator.address()],
            Address([3; 20]),
            12,
            3,
            Hash([4; 32]),
            Hash([5; 32]),
            1,
            0,
        );
        sign_hub_registration_bound(&mut hub, &coordinator, &auth.chain_id, &auth.genesis).unwrap();
        let mut grant = GrantRegistration::unsigned(
            coordinator.address(),
            7,
            TreasuryId::OvlBuilder,
            Address([6; 20]),
            Amount::from_base_units(100),
            CommunityGrantKind::Micro,
            vec![],
            Hash::ZERO,
            0,
        );
        sign_grant_registration_bound(&mut grant, &coordinator, &auth.chain_id, &auth.genesis)
            .unwrap();
        let mut mission = MissionRegistration::unsigned(
            coordinator.address(),
            TreasuryId::OvlBuilder,
            Amount::from_base_units(50),
            Hash([10; 32]),
            0,
        );
        sign_mission_registration_bound(&mut mission, &coordinator, &auth.chain_id, &auth.genesis)
            .unwrap();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.hub_registrations = vec![hub.clone()];
        block.grant_registrations = vec![grant.clone()];
        block.mission_registrations = vec![mission.clone()];
        block.header.tx_root = block.compute_body_root();

        let root_before = canonical_community_root(&store).unwrap();
        let summary_before = load_canonical_community_summary(&store).unwrap();
        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        store.write_batch(result.batch).unwrap();
        assert!(load_hub_registration(&store, &hub.registration_id())
            .unwrap()
            .is_some());
        assert!(load_grant_registration(&store, &grant.registration_id())
            .unwrap()
            .is_some());
        assert!(
            load_mission_registration(&store, &mission.registration_id())
                .unwrap()
                .is_some()
        );
        assert_eq!(
            load_hub_coordinator_nonce(&store, &coordinator.address()).unwrap(),
            1
        );
        assert_ne!(canonical_community_root(&store).unwrap(), root_before);

        store
            .write_batch(revert_journal_batched(&result.journal).unwrap())
            .unwrap();
        assert!(load_hub_registration(&store, &hub.registration_id())
            .unwrap()
            .is_none());
        assert_eq!(
            load_canonical_community_summary(&store).unwrap(),
            summary_before
        );
        assert_eq!(canonical_community_root(&store).unwrap(), root_before);
    }

    #[test]
    fn signed_treasury_disbursement_debits_and_reverts() {
        use crate::governance_state::{
            authorization_policy_root, load_protocol_treasury, load_treasury_disbursement,
            load_treasury_nonce, put_treasury_controller_into, put_treasury_into,
        };
        use agora_crypto::sign_treasury_disbursement_bound;
        use agora_types::{TreasuryBalance, TreasuryDisbursement, TreasuryId};

        let store = StateStore::open_in_memory();
        let controller = KeyPair::from_secret_bytes(&[21; 32]).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let mut fund = WriteBatch::new();
        put_treasury_into(
            &mut fund,
            &TreasuryBalance::new(
                TreasuryId::OvlBuilder,
                NativeAssetId::OVL,
                Amount::from_base_units(1_000),
            )
            .unwrap(),
        )
        .unwrap();
        put_treasury_controller_into(&mut fund, TreasuryId::OvlBuilder, controller.address())
            .unwrap();
        store.write_batch(fund).unwrap();

        let beneficiary = Address([9; 20]);
        let mut spend = TreasuryDisbursement::unsigned(
            TreasuryId::OvlBuilder,
            beneficiary,
            Amount::from_base_units(250),
            Hash([3; 32]),
            authorization_policy_root(),
            0,
        );
        sign_treasury_disbursement_bound(&mut spend, &controller, &auth.chain_id, &auth.genesis)
            .unwrap();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 1,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.treasury_disbursements = vec![spend.clone()];
        block.header.tx_root = block.compute_body_root();

        let before = load_protocol_treasury(&store, TreasuryId::OvlBuilder).unwrap();
        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        store.write_batch(result.batch).unwrap();
        assert_eq!(
            load_protocol_treasury(&store, TreasuryId::OvlBuilder)
                .unwrap()
                .balance,
            Amount::from_base_units(750)
        );
        assert_eq!(
            load_treasury_nonce(&store, TreasuryId::OvlBuilder).unwrap(),
            1
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &beneficiary)
                .unwrap()
                .balance,
            250
        );
        assert_eq!(
            load_treasury_disbursement(&store, &spend.disbursement_id())
                .unwrap()
                .unwrap(),
            spend
        );

        store
            .write_batch(revert_journal_batched(&result.journal).unwrap())
            .unwrap();
        assert_eq!(
            load_protocol_treasury(&store, TreasuryId::OvlBuilder).unwrap(),
            before
        );
        assert_eq!(
            load_treasury_nonce(&store, TreasuryId::OvlBuilder).unwrap(),
            0
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &beneficiary)
                .unwrap()
                .balance,
            0
        );
        assert!(load_treasury_disbursement(&store, &spend.disbursement_id())
            .unwrap()
            .is_none());

        let mut wrong_root = spend.clone();
        wrong_root.authorization_root = Hash([8; 32]);
        let mut reject = block.clone();
        reject.treasury_disbursements = vec![wrong_root];
        reject.header.tx_root = reject.compute_body_root();
        assert!(apply_block_batched_with_auth(&store, &reject, 0, Some(&auth)).is_err());
    }

    #[test]
    fn signed_vesting_unlock_credits_and_reverts() {
        use crate::block_zero::BlockZeroVesting;
        use crate::governance_state::{
            load_vesting_nonce, load_vesting_unlock, load_vesting_unlocked,
            put_vesting_schedules_into,
        };
        use agora_crypto::sign_vesting_unlock_bound;
        use agora_types::{vesting_schedule_id, VestingUnlock};

        let store = StateStore::open_in_memory();
        let beneficiary = KeyPair::from_secret_bytes(&[22; 32]).unwrap();
        let genesis = GenesisBuilder::default().ignite(&store).unwrap();
        let auth = TxAuthContext {
            chain_id: "agora-trident-testnet-1".into(),
            genesis,
            data_availability_network_fingerprint: None,
        };
        let schedule = BlockZeroVesting {
            asset: NativeAssetId::OVL,
            address: beneficiary.address(),
            amount: 100,
            start_timestamp_ms: 10,
            cliff_timestamp_ms: 20,
            end_timestamp_ms: 30,
        };
        let schedule_id = vesting_schedule_id(
            schedule.asset,
            &schedule.address,
            schedule.amount,
            schedule.start_timestamp_ms,
            schedule.cliff_timestamp_ms,
            schedule.end_timestamp_ms,
        );
        let mut fund = WriteBatch::new();
        put_vesting_schedules_into(&mut fund, &[schedule]).unwrap();
        store.write_batch(fund).unwrap();

        let mut claim = VestingUnlock::unsigned(
            NativeAssetId::OVL,
            beneficiary.address(),
            schedule_id,
            Amount::from_base_units(50),
            0,
        );
        sign_vesting_unlock_bound(&mut claim, &beneficiary, &auth.chain_id, &auth.genesis).unwrap();

        let coinbase = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::ZERO,
                address: Address::ZERO,
            }],
            1,
        );
        let mut block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![genesis],
                timestamp_ms: 20,
                bits: 0,
                nonce: 0,
                tx_root: Hash::ZERO,
            },
            vec![coinbase],
        );
        block.vesting_unlocks = vec![claim.clone()];
        block.header.tx_root = block.compute_body_root();

        let result = apply_block_batched_with_auth(&store, &block, 0, Some(&auth)).unwrap();
        store.write_batch(result.batch).unwrap();
        assert_eq!(load_vesting_unlocked(&store, &schedule_id).unwrap(), 50);
        assert_eq!(
            load_vesting_nonce(&store, &beneficiary.address()).unwrap(),
            1
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &beneficiary.address())
                .unwrap()
                .balance,
            50
        );
        assert_eq!(
            load_vesting_unlock(&store, &claim.unlock_id())
                .unwrap()
                .unwrap(),
            claim
        );

        store
            .write_batch(revert_journal_batched(&result.journal).unwrap())
            .unwrap();
        assert_eq!(load_vesting_unlocked(&store, &schedule_id).unwrap(), 0);
        assert_eq!(
            load_vesting_nonce(&store, &beneficiary.address()).unwrap(),
            0
        );
        assert_eq!(
            load_account(&store, NativeAssetId::OVL, &beneficiary.address())
                .unwrap()
                .balance,
            0
        );
        assert!(load_vesting_unlock(&store, &claim.unlock_id())
            .unwrap()
            .is_none());

        let mut early = block.clone();
        early.header.timestamp_ms = 19;
        early.header.tx_root = early.compute_body_root();
        assert!(apply_block_batched_with_auth(&store, &early, 0, Some(&auth)).is_err());
    }
}

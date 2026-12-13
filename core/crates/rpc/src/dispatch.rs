use agora_types::{
    AccountTransfer, Address, Amount, Block, DataCommitmentAuthorization, DataCommitmentSource,
    DrcAccountPolicyTx, DrcCheckCancelTx, DrcCheckCashTx, DrcCheckCreateTx, DrcDepositPreauthTx,
    DrcEscrowCancelTx, DrcEscrowCreateTx, DrcEscrowFinishTx, DrcIssuedTransferTx,
    DrcLedgerObjectKind, DrcPaymentChannelClaimTx, DrcPaymentChannelCloseTx,
    DrcPaymentChannelCreateTx, DrcPaymentChannelFundTx, DrcPaymentReceipt, DrcPaymentTx,
    DrcRegularKeyTx, DrcSignerListTx, DrcTicketCreateTx, DrcTrustLineSetTx, Hash, OvlExecutionTx,
    TltCovenantTx, Transaction,
};
use serde_json::{json, Value};

use crate::{
    backend::RpcBackend,
    drc_trust_line_params::{parse_holder_issuer_asset, parse_issued_asset_id},
    error::RpcError,
    methods::{RpcMethod, RpcRequest, RpcResponse},
};

/// Dispatches JSON-RPC style requests against an [`RpcBackend`].
#[derive(Debug)]
pub struct RpcDispatcher<B: RpcBackend> {
    backend: B,
}

impl<B: RpcBackend> RpcDispatcher<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn handle(&mut self, req: RpcRequest) -> RpcResponse {
        let id = req.id.clone();
        match self.dispatch(&req) {
            Ok(result) => RpcResponse::ok(id, result),
            Err(err) => RpcResponse::err(id, &err),
        }
    }

    fn dispatch(&mut self, req: &RpcRequest) -> Result<Value, RpcError> {
        if req.method.starts_with("eth_")
            || req.method.starts_with("net_")
            || req.method == "web3_clientVersion"
        {
            return self.backend.ovl_ethereum_rpc(&req.method, &req.params);
        }
        let method = RpcMethod::parse(&req.method)
            .ok_or_else(|| RpcError::MethodNotFound(req.method.clone()))?;
        match method {
            RpcMethod::GetDagTips => {
                let tips: Vec<String> = self
                    .backend
                    .dag_tips()
                    .into_iter()
                    .map(|h| h.to_hex())
                    .collect();
                Ok(json!(tips))
            }
            RpcMethod::GetBlock => {
                let hash = param_hash(&req.params, "hash")?;
                let block = self
                    .backend
                    .get_block(&hash)
                    .ok_or_else(|| RpcError::NotFound(hash.to_hex()))?;
                Ok(block_to_explorer_json(&block))
            }
            RpcMethod::GetTransaction => {
                let tx_id = param_hash(&req.params, "tx_id")?;
                let lookup = self.backend.get_transaction(&tx_id)?;
                Ok(tx_lookup_to_json(&lookup))
            }
            RpcMethod::GetMempool => {
                let limit = optional_limit(&req.params, 128)?;
                let entries = self.backend.get_mempool(limit)?;
                Ok(json!({
                    "count": entries.len(),
                    "transactions": entries.iter().map(mempool_entry_to_json).collect::<Vec<_>>(),
                }))
            }
            RpcMethod::GetNodeInfo => {
                let info = self.backend.get_node_info()?;
                Ok(node_info_to_json(&info))
            }
            RpcMethod::EstimateFee => {
                let fee = self.backend.estimate_fee()?;
                Ok(json!({
                    "min_relay_fee": fee.min_relay_fee,
                    "suggested_fee": fee.suggested_fee,
                }))
            }
            RpcMethod::SubmitTransaction => {
                let raw = tx_param(&req.params)?;
                let tx: Transaction = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_transaction(tx)?;
                Ok(json!({ "tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitTltCovenant => {
                let raw = req
                    .params
                    .get("covenant")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: TltCovenantTx = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_tlt_covenant(tx)?;
                Ok(json!({ "tx_id": id.to_hex() }))
            }
            RpcMethod::GetTltCovenant => {
                let tx_id = param_hash(&req.params, "tx_id")?;
                let lookup = self.backend.get_tlt_covenant(&tx_id)?;
                Ok(covenant_lookup_to_json(&lookup))
            }
            RpcMethod::SubmitDataCommitment => {
                let raw = req
                    .params
                    .get("authorization")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let authorization: DataCommitmentAuthorization = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_data_commitment(authorization)?;
                Ok(json!({ "authorization_id": id.to_hex() }))
            }
            RpcMethod::GetDataCommitment => {
                let authorization_id = optional_hash(&req.params, "authorization_id")?;
                let source = optional_data_commitment_source(&req.params)?;
                let sequence = optional_u64_opt(&req.params, "sequence")?;
                let lookup = self.backend.get_data_commitment(
                    authorization_id.as_ref(),
                    source,
                    sequence,
                )?;
                Ok(data_commitment_lookup_to_json(&lookup))
            }
            RpcMethod::SubmitAccountTransfer => {
                let raw = req
                    .params
                    .get("account_transfer")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: AccountTransfer = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_account_transfer(tx)?;
                Ok(json!({ "account_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitOvlExecution => {
                let raw = req
                    .params
                    .get("execution")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: OvlExecutionTx = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_ovl_execution(tx)?;
                Ok(json!({ "execution_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcPayment => {
                let raw = req
                    .params
                    .get("payment")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcPaymentTx = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                tx.validate_envelope_version()
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_drc_payment(tx)?;
                Ok(json!({ "payment_id": id.to_hex() }))
            }
            RpcMethod::GetDrcPayment => {
                let payment_id = param_hash(&req.params, "payment_id")?;
                let receipt = self.backend.get_drc_payment(&payment_id)?;
                Ok(json!({
                    "payment_id": payment_id.to_hex(),
                    "status": if receipt.is_some() { "settled" } else { "unknown" },
                    "receipt": receipt.as_ref().map(drc_payment_receipt_to_json),
                }))
            }
            RpcMethod::GetDrcPaymentByInvoice => {
                let (recipient, invoice_id) = drc_invoice_params(&req.params)?;
                let receipt = self
                    .backend
                    .get_drc_payment_by_invoice(&recipient, &invoice_id)?;
                Ok(json!({
                    "recipient": recipient.to_bech32(),
                    "invoice_id": invoice_id.to_hex(),
                    "payment_id": receipt.as_ref().map(|receipt| receipt.payment_id.to_hex()),
                    "status": if receipt.is_some() { "settled" } else { "unknown" },
                    "receipt": receipt.as_ref().map(drc_payment_receipt_to_json),
                }))
            }
            RpcMethod::SubmitDrcAccountPolicy => {
                let raw = req
                    .params
                    .get("policy")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcAccountPolicyTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_account_policy(tx)?;
                Ok(json!({ "policy_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcAccountPolicy => {
                let account = param_address(&req.params, "account")?;
                match self.backend.get_drc_account_policy(&account)? {
                    Some((policy, nonce)) => Ok(json!({
                        "account": account.to_bech32(),
                        "status": "known",
                        "policy": {
                            "version": policy.version,
                            "require_destination_tag": policy.require_destination_tag,
                            "deposit_auth_required": policy.deposit_auth_required,
                            "master_key_disabled": policy.master_key_disabled,
                        },
                        "account_nonce": nonce,
                    })),
                    None => Ok(json!({
                        "account": account.to_bech32(),
                        "status": "unknown",
                        "policy": null,
                        "account_nonce": null,
                    })),
                }
            }
            RpcMethod::SubmitDrcDepositPreauth => {
                let raw = req
                    .params
                    .get("preauth")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcDepositPreauthTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_deposit_preauth(tx)?;
                Ok(json!({ "preauth_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcDepositPreauth => {
                let (owner, authorized_source) = drc_deposit_preauth_params(&req.params)?;
                match self
                    .backend
                    .get_drc_deposit_preauth(&owner, &authorized_source)?
                {
                    Some(status) => Ok(json!({
                        "owner": owner.to_bech32(),
                        "authorized_source": authorized_source.to_bech32(),
                        "status": "known",
                        "preauthorized": status.preauthorized,
                        "deposit_auth_required": status.deposit_auth_required,
                        "deposit_authorized": status.deposit_authorized,
                    })),
                    None => Ok(json!({
                        "owner": owner.to_bech32(),
                        "authorized_source": authorized_source.to_bech32(),
                        "status": "unknown",
                        "preauthorized": null,
                        "deposit_auth_required": null,
                        "deposit_authorized": null,
                    })),
                }
            }
            RpcMethod::SubmitDrcRegularKey => {
                let raw = req
                    .params
                    .get("regular_key")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcRegularKeyTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_regular_key(tx)?;
                Ok(json!({ "regular_key_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcAccountKeys => {
                let account = param_address(&req.params, "account")?;
                match self.backend.get_drc_account_keys(&account)? {
                    Some((regular_key, nonce)) => Ok(json!({
                        "account": account.to_bech32(),
                        "status": "known",
                        "regular_key": regular_key.map(|key| key.to_bech32()),
                        "account_nonce": nonce,
                    })),
                    None => Ok(json!({
                        "account": account.to_bech32(),
                        "status": "unknown",
                        "regular_key": null,
                        "account_nonce": null,
                    })),
                }
            }
            RpcMethod::SubmitDrcSignerList => {
                let raw = req
                    .params
                    .get("signer_list")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcSignerListTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_signer_list(tx)?;
                Ok(json!({ "signer_list_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcTicketCreate => {
                let raw = req
                    .params
                    .get("ticket_create")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcTicketCreateTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_ticket_create(tx)?;
                Ok(json!({ "ticket_create_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcTicket => {
                let (owner, ticket_sequence) = drc_ticket_params(&req.params)?;
                self.backend.get_drc_ticket(&owner, ticket_sequence)
            }
            RpcMethod::SubmitDrcEscrowCreate => {
                let raw = req
                    .params
                    .get("escrow_create")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcEscrowCreateTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_escrow_create(tx)?;
                Ok(json!({ "escrow_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcEscrowFinish => {
                let raw = req
                    .params
                    .get("escrow_finish")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcEscrowFinishTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_escrow_finish(tx)?;
                Ok(json!({ "finish_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcEscrowCancel => {
                let raw = req
                    .params
                    .get("escrow_cancel")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcEscrowCancelTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_escrow_cancel(tx)?;
                Ok(json!({ "cancel_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcEscrow => {
                let escrow_id = param_hash(&req.params, "escrow_id")?;
                self.backend.get_drc_escrow(&escrow_id)
            }
            RpcMethod::GetDrcEscrowReceipt => {
                let escrow_id = param_hash(&req.params, "escrow_id")?;
                self.backend.get_drc_escrow_receipt(&escrow_id)
            }
            RpcMethod::SubmitDrcCheckCreate => {
                let raw = req
                    .params
                    .get("check_create")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcCheckCreateTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_check_create(tx)?;
                Ok(json!({ "check_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcCheckCash => {
                let raw = req
                    .params
                    .get("check_cash")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcCheckCashTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_check_cash(tx)?;
                Ok(json!({ "cash_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcCheckCancel => {
                let raw = req
                    .params
                    .get("check_cancel")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcCheckCancelTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_check_cancel(tx)?;
                Ok(json!({ "cancel_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcCheck => {
                let check_id = param_hash(&req.params, "check_id")?;
                self.backend.get_drc_check(&check_id)
            }
            RpcMethod::GetDrcCheckReceipt => {
                let check_id = param_hash(&req.params, "check_id")?;
                self.backend.get_drc_check_receipt(&check_id)
            }
            RpcMethod::SubmitDrcPaymentChannelCreate => {
                let raw = req
                    .params
                    .get("payment_channel_create")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcPaymentChannelCreateTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_payment_channel_create(tx)?;
                Ok(json!({ "channel_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcPaymentChannelFund => {
                let raw = req
                    .params
                    .get("payment_channel_fund")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcPaymentChannelFundTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_payment_channel_fund(tx)?;
                Ok(json!({ "fund_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcPaymentChannelClaim => {
                let raw = req
                    .params
                    .get("payment_channel_claim")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcPaymentChannelClaimTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_payment_channel_claim(tx)?;
                Ok(json!({ "claim_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcPaymentChannelClose => {
                let raw = req
                    .params
                    .get("payment_channel_close")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcPaymentChannelCloseTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_payment_channel_close(tx)?;
                Ok(json!({ "close_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcPaymentChannel => {
                let channel_id = param_hash(&req.params, "channel_id")?;
                self.backend.get_drc_payment_channel(&channel_id)
            }
            RpcMethod::GetDrcPaymentChannelReceipt => {
                let channel_id = param_hash(&req.params, "channel_id")?;
                self.backend.get_drc_payment_channel_receipt(&channel_id)
            }
            RpcMethod::GetDrcPaymentChannelFundEvent => {
                let fund_tx_id = param_hash(&req.params, "fund_tx_id")?;
                self.backend.get_drc_payment_channel_fund_event(&fund_tx_id)
            }
            RpcMethod::GetDrcPaymentChannelClaimEvent => {
                let claim_tx_id = param_hash(&req.params, "claim_tx_id")?;
                self.backend
                    .get_drc_payment_channel_claim_event(&claim_tx_id)
            }
            RpcMethod::GetDrcPaymentChannelScheduleEvent => {
                let close_tx_id = param_hash(&req.params, "close_tx_id")?;
                self.backend
                    .get_drc_payment_channel_schedule_event(&close_tx_id)
            }
            RpcMethod::VerifyDrcPaymentChannelClaim => {
                let channel_id = param_hash(&req.params, "channel_id")?;
                let cumulative_authorized = param_amount(&req.params, "cumulative_authorized")?;
                let channel_claim_signature =
                    param_hex_bytes(&req.params, "channel_claim_signature")?;
                self.backend.verify_drc_payment_channel_claim(
                    &channel_id,
                    cumulative_authorized,
                    &channel_claim_signature,
                )
            }
            RpcMethod::SubmitDrcTrustLineSet => {
                let raw = req
                    .params
                    .get("trust_line_set")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcTrustLineSetTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_trust_line_set(tx)?;
                Ok(json!({ "trust_line_set_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcIssuedTransfer => {
                let raw = req
                    .params
                    .get("issued_transfer")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: DrcIssuedTransferTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_issued_transfer(tx)?;
                Ok(json!({ "issued_transfer_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcTrustLine => {
                let (holder, asset) = parse_holder_issuer_asset(&req.params)?;
                self.backend.get_drc_trust_line(&holder, &asset)
            }
            RpcMethod::GetDrcIssuerLiability => {
                let asset = parse_issued_asset_id(&req.params)?;
                self.backend.get_drc_issuer_liability(&asset)
            }
            RpcMethod::GetDrcIssuedTransferReceipt => {
                let transfer_tx_id = param_hash(&req.params, "transfer_tx_id")?;
                self.backend
                    .get_drc_issued_transfer_receipt(&transfer_tx_id)
            }
            RpcMethod::SubmitDrcIssuedAssetPolicySet => {
                let raw = req
                    .params
                    .get("issued_asset_policy_set")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: agora_types::DrcIssuedAssetPolicySetTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_issued_asset_policy_set(tx)?;
                Ok(json!({ "policy_set_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcTrustLineIssuerControl => {
                let raw = req
                    .params
                    .get("trust_line_issuer_control")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: agora_types::DrcTrustLineIssuerControlTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_trust_line_issuer_control(tx)?;
                Ok(json!({ "issuer_control_tx_id": id.to_hex() }))
            }
            RpcMethod::SubmitDrcIssuedClawback => {
                let raw = req
                    .params
                    .get("issued_clawback")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: agora_types::DrcIssuedClawbackTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_issued_clawback(tx)?;
                Ok(json!({ "clawback_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcIssuedAssetPolicy => {
                let asset = parse_issued_asset_id(&req.params)?;
                self.backend.get_drc_issued_asset_policy(&asset)
            }
            RpcMethod::GetDrcIssuedAssetPolicyReceipt => {
                let policy_set_tx_id = param_hash(&req.params, "policy_set_tx_id")?;
                self.backend
                    .get_drc_issued_asset_policy_receipt(&policy_set_tx_id)
            }
            RpcMethod::GetDrcTrustLineIssuerControlReceipt => {
                let control_tx_id = param_hash(&req.params, "control_tx_id")?;
                self.backend
                    .get_drc_trust_line_issuer_control_receipt(&control_tx_id)
            }
            RpcMethod::GetDrcIssuedClawbackReceipt => {
                let clawback_tx_id = param_hash(&req.params, "clawback_tx_id")?;
                self.backend
                    .get_drc_issued_clawback_receipt(&clawback_tx_id)
            }
            RpcMethod::SubmitDrcOfferCreate => {
                let raw = req
                    .params
                    .get("offer_create")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: agora_types::DrcOfferCreateTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_offer_create(tx)?;
                Ok(json!({ "offer_id": id.to_hex(), "simulated_fill": false }))
            }
            RpcMethod::SubmitDrcOfferCancel => {
                let raw = req
                    .params
                    .get("offer_cancel")
                    .cloned()
                    .unwrap_or_else(|| req.params.clone());
                let tx: agora_types::DrcOfferCancelTx = serde_json::from_value(raw)
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                tx.validate_structure()
                    .map_err(|error| RpcError::InvalidParams(error.to_string()))?;
                let id = self.backend.submit_drc_offer_cancel(tx)?;
                Ok(json!({ "cancel_tx_id": id.to_hex() }))
            }
            RpcMethod::GetDrcOffer => {
                let offer_id = param_hash(&req.params, "offer_id")?;
                self.backend.get_drc_offer(&offer_id)
            }
            RpcMethod::GetDrcAccountOffers => {
                let account = param_address(&req.params, "account")?;
                let cursor = match req.params.get("cursor") {
                    Some(value) if !value.is_null() => Some(
                        serde_json::from_value(value.clone())
                            .map_err(|error| RpcError::InvalidParams(error.to_string()))?,
                    ),
                    _ => None,
                };
                let limit = optional_u64_opt(&req.params, "limit")?.map(|value| value as usize);
                self.backend.get_drc_account_offers(&account, cursor, limit)
            }
            RpcMethod::GetDrcBookOffers => {
                let book = crate::drc_trust_line_params::parse_drc_offer_book(&req.params)
                    .or_else(|typed| {
                        serde_json::from_value::<agora_types::DrcOfferBook>(req.params.clone())
                            .map_err(|_| typed)
                            .and_then(|book| {
                                book.validate()
                                    .map(|_| book)
                                    .map_err(|error| RpcError::InvalidParams(error.to_string()))
                            })
                    })?;
                let cursor = match req.params.get("cursor") {
                    Some(value) if !value.is_null() => Some(
                        serde_json::from_value(value.clone())
                            .map_err(|error| RpcError::InvalidParams(error.to_string()))?,
                    ),
                    _ => None,
                };
                let limit = optional_u64_opt(&req.params, "limit")?.map(|value| value as usize);
                self.backend.get_drc_book_offers(&book, cursor, limit)
            }
            RpcMethod::GetDrcObject => {
                let object_id = param_hash(&req.params, "object_id")?;
                let object = self.backend.get_drc_object(&object_id)?;
                Ok(json!({
                    "object_id": object_id.to_hex(),
                    "status": if object.is_some() { "live" } else { "unknown" },
                    "object": object,
                }))
            }
            RpcMethod::GetDrcAccountObjects => {
                let owner = param_address(&req.params, "account")?;
                let kind = optional_drc_object_kind(&req.params)?;
                let limit = optional_drc_object_limit(&req.params)?;
                let cursor = optional_string(&req.params, "cursor")?;
                serde_json::to_value(self.backend.get_drc_account_objects(
                    &owner,
                    kind,
                    limit,
                    cursor.as_deref(),
                )?)
                .map_err(|error| RpcError::Internal(error.to_string()))
            }
            RpcMethod::GetDrcOperation => {
                let operation_id = param_hash(&req.params, "operation_id")?;
                let receipt = self.backend.get_drc_operation(&operation_id)?;
                Ok(json!({
                    "operation_id": operation_id.to_hex(),
                    "status": if receipt.is_some() { "accepted" } else { "unknown" },
                    "receipt": receipt,
                }))
            }
            RpcMethod::GetDrcTransaction => {
                let transaction_id = param_hash(&req.params, "transaction_id")?;
                let receipt = self.backend.get_drc_transaction(&transaction_id)?;
                Ok(json!({
                    "transaction_id": transaction_id.to_hex(),
                    "status": if receipt.is_some() { "accepted" } else { "unknown" },
                    "receipt": receipt,
                }))
            }
            RpcMethod::GetDrcAccountSignerList => {
                let account = param_address(&req.params, "account")?;
                match self.backend.get_drc_account_signer_list(&account)? {
                    Some((quorum, entry_count, nonce)) => Ok(json!({
                        "account": account.to_bech32(),
                        "status": "known",
                        "quorum": quorum,
                        "entry_count": entry_count,
                        "account_nonce": nonce,
                    })),
                    None => Ok(json!({
                        "account": account.to_bech32(),
                        "status": "unknown",
                        "quorum": null,
                        "entry_count": null,
                        "account_nonce": null,
                    })),
                }
            }
            RpcMethod::GetBalance => {
                let address = param_address(&req.params, "address")?;
                let bal = self.backend.get_balance(&address);
                Ok(json!({
                    "address": address.to_bech32(),
                    "balance": bal.as_base_units(),
                }))
            }
            RpcMethod::GetAccountBalances => {
                let address = param_address(&req.params, "address")?;
                let balances = self.backend.get_account_balances(&address)?;
                Ok(json!({
                    "address": address.to_bech32(),
                    "tlt": { "balance": balances.tlt },
                    "ovl": { "balance": balances.ovl, "nonce": balances.ovl_nonce },
                    "drc": { "balance": balances.drc, "nonce": balances.drc_nonce },
                }))
            }
            RpcMethod::GetUtxos => {
                let address = param_address(&req.params, "address")?;
                let utxos = self.backend.get_utxos(&address)?;
                Ok(json!({
                    "address": address.to_bech32(),
                    "utxos": utxos.iter().map(|u| json!({
                        "tx_id": u.outpoint.tx_id.to_hex(),
                        "index": u.outpoint.index,
                        "value": u.value.as_base_units(),
                    })).collect::<Vec<_>>(),
                }))
            }
            RpcMethod::FundAddress => {
                let address = param_address(&req.params, "address")?;
                let amount = param_amount(&req.params, "amount")?;
                let bal = self.backend.fund_address(address, amount)?;
                Ok(json!({
                    "address": address.to_bech32(),
                    "balance": bal.as_base_units(),
                }))
            }
            RpcMethod::GetBlockTemplate => {
                let block = self.backend.get_block_template()?;
                let randomx_epoch = self.backend.randomx_epoch(&block.header.parents);
                // Wrap the block so miners receive the blue-score–anchored RandomX epoch.
                // Native serde shape (`Hash` as byte arrays) is preserved under `block`.
                let block_value =
                    serde_json::to_value(&block).map_err(|e| RpcError::Internal(e.to_string()))?;
                Ok(json!({
                    "block": block_value,
                    "randomx_epoch": randomx_epoch,
                }))
            }
            RpcMethod::SubmitBlock => {
                let raw = block_param(&req.params)?;
                let block: Block = serde_json::from_value(raw)
                    .map_err(|e| RpcError::InvalidParams(e.to_string()))?;
                let id = self.backend.submit_block(block)?;
                Ok(json!({ "block_id": id.to_hex() }))
            }
            RpcMethod::GetFinality => {
                let hash = param_hash(&req.params, "hash")?;
                self.backend.get_finality(&hash)
            }
            RpcMethod::GetFinalizedTip => self.backend.get_finalized_tip(),
            RpcMethod::SubmitAttestation => {
                let att = req
                    .params
                    .get("attestation")
                    .cloned()
                    .or_else(|| {
                        if req.params.is_object() {
                            Some(req.params.clone())
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| RpcError::InvalidParams("missing attestation object".into()))?;
                self.backend.submit_attestation(att)
            }
            RpcMethod::GetValidatorSet => {
                let asset = param_string(&req.params, "asset")?;
                let epoch = optional_u64_opt(&req.params, "epoch")?;
                self.backend.get_validator_set(&asset, epoch)
            }
            RpcMethod::GetValidator => {
                let asset = param_string(&req.params, "asset")?;
                let operator = param_address(&req.params, "operator")?;
                self.backend.get_validator(&asset, &operator)
            }
            RpcMethod::GetRewardPool => {
                let asset = param_string(&req.params, "asset")?;
                self.backend.get_reward_pool(&asset)
            }
            RpcMethod::GetNativeAssetSupply => {
                let asset = param_string(&req.params, "asset")?;
                self.backend.get_native_asset_supply(&asset)
            }
            RpcMethod::GetProtocolTreasuries => self.backend.get_protocol_treasuries(),
            RpcMethod::GetCommunityRegistry => {
                let limit = optional_limit(&req.params, 64)?;
                self.backend.get_community_registry(limit)
            }
            RpcMethod::SubmitPassportAttestation => {
                let raw =
                    req.params.get("attestation").cloned().ok_or_else(|| {
                        RpcError::InvalidParams("missing attestation object".into())
                    })?;
                let attestation: agora_types::PassportAttestation = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_passport_attestation(attestation)?;
                Ok(json!({ "attestation_id": id.to_hex() }))
            }
            RpcMethod::GetPassportAttestation => {
                let id = param_hash(&req.params, "attestation_id")?;
                self.backend.get_passport_attestation(&id)
            }
            RpcMethod::GetPassportIssuerNonce => {
                let issuer = param_address(&req.params, "issuer")?;
                self.backend.get_passport_issuer_nonce(&issuer)
            }
            RpcMethod::SubmitHubRegistration => {
                let raw =
                    req.params.get("registration").cloned().ok_or_else(|| {
                        RpcError::InvalidParams("missing registration object".into())
                    })?;
                let registration: agora_types::HubRegistration = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_hub_registration(registration)?;
                Ok(json!({ "registration_id": id.to_hex() }))
            }
            RpcMethod::GetHubRegistration => {
                let id = param_hash(&req.params, "registration_id")?;
                self.backend.get_hub_registration(&id)
            }
            RpcMethod::GetHubCoordinatorNonce => {
                let coordinator = param_address(&req.params, "coordinator")?;
                self.backend.get_hub_coordinator_nonce(&coordinator)
            }
            RpcMethod::SubmitGrantRegistration => {
                let raw =
                    req.params.get("registration").cloned().ok_or_else(|| {
                        RpcError::InvalidParams("missing registration object".into())
                    })?;
                let registration: agora_types::GrantRegistration = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_grant_registration(registration)?;
                Ok(json!({ "registration_id": id.to_hex() }))
            }
            RpcMethod::GetGrantRegistration => {
                let id = param_hash(&req.params, "registration_id")?;
                self.backend.get_grant_registration(&id)
            }
            RpcMethod::GetGrantRegistrarNonce => {
                let registrar = param_address(&req.params, "registrar")?;
                self.backend.get_grant_registrar_nonce(&registrar)
            }
            RpcMethod::SubmitMissionRegistration => {
                let raw =
                    req.params.get("registration").cloned().ok_or_else(|| {
                        RpcError::InvalidParams("missing registration object".into())
                    })?;
                let registration: agora_types::MissionRegistration = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_mission_registration(registration)?;
                Ok(json!({ "registration_id": id.to_hex() }))
            }
            RpcMethod::GetMissionRegistration => {
                let id = param_hash(&req.params, "registration_id")?;
                self.backend.get_mission_registration(&id)
            }
            RpcMethod::GetMissionSponsorNonce => {
                let sponsor = param_address(&req.params, "sponsor")?;
                self.backend.get_mission_sponsor_nonce(&sponsor)
            }
            RpcMethod::SubmitTreasuryDisbursement => {
                let raw =
                    req.params.get("disbursement").cloned().ok_or_else(|| {
                        RpcError::InvalidParams("missing disbursement object".into())
                    })?;
                let spend: agora_types::TreasuryDisbursement = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_treasury_disbursement(spend)?;
                Ok(json!({ "disbursement_id": id.to_hex() }))
            }
            RpcMethod::GetTreasuryDisbursement => {
                let id = param_hash(&req.params, "disbursement_id")?;
                self.backend.get_treasury_disbursement(&id)
            }
            RpcMethod::GetTreasuryNonce => {
                let treasury = parse_treasury_id(&param_string(&req.params, "treasury")?)?;
                self.backend.get_treasury_nonce(treasury)
            }
            RpcMethod::SubmitVestingUnlock => {
                let raw = req
                    .params
                    .get("unlock")
                    .cloned()
                    .ok_or_else(|| RpcError::InvalidParams("missing unlock object".into()))?;
                let claim: agora_types::VestingUnlock = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_vesting_unlock(claim)?;
                Ok(json!({ "unlock_id": id.to_hex() }))
            }
            RpcMethod::GetVestingUnlock => {
                let id = param_hash(&req.params, "unlock_id")?;
                self.backend.get_vesting_unlock(&id)
            }
            RpcMethod::GetVestingNonce => {
                let beneficiary = param_address(&req.params, "beneficiary")?;
                self.backend.get_vesting_nonce(&beneficiary)
            }
            RpcMethod::SubmitCivicProposal => {
                let raw = req
                    .params
                    .get("proposal")
                    .cloned()
                    .ok_or_else(|| RpcError::InvalidParams("missing proposal object".into()))?;
                let proposal: agora_types::CivicProposalTx = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_civic_proposal(proposal)?;
                Ok(json!({ "proposal_id": id.to_hex() }))
            }
            RpcMethod::GetCivicProposal => {
                let id = param_hash(&req.params, "proposal_id")?;
                self.backend.get_civic_proposal(&id)
            }
            RpcMethod::GetCivicAuthorNonce => {
                let author = param_address(&req.params, "author")?;
                self.backend.get_civic_author_nonce(&author)
            }
            RpcMethod::ListCivicProposals => {
                let limit = optional_limit(&req.params, 64)?;
                self.backend.list_civic_proposals(limit)
            }
            RpcMethod::SubmitCivicVote => {
                let raw = req
                    .params
                    .get("vote")
                    .cloned()
                    .ok_or_else(|| RpcError::InvalidParams("missing vote object".into()))?;
                let vote: agora_types::CivicVoteTx = serde_json::from_value(raw)
                    .map_err(|err| RpcError::InvalidParams(err.to_string()))?;
                let id = self.backend.submit_civic_vote(vote)?;
                Ok(json!({ "vote_id": id.to_hex() }))
            }
            RpcMethod::GetCivicBallot => {
                let proposal_id = param_hash(&req.params, "proposal_id")?;
                let voter = param_address(&req.params, "voter")?;
                self.backend.get_civic_ballot(&proposal_id, &voter)
            }
            RpcMethod::GetCivicVoterNonce => {
                let voter = param_address(&req.params, "voter")?;
                self.backend.get_civic_voter_nonce(&voter)
            }
            RpcMethod::GetCivicSummary => self.backend.get_civic_summary(),
            RpcMethod::SubmitStakeTx => {
                let stake_tx = req
                    .params
                    .get("stake_tx")
                    .cloned()
                    .or_else(|| {
                        if req.params.is_object() {
                            Some(req.params.clone())
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| RpcError::InvalidParams("missing stake_tx object".into()))?;
                self.backend.submit_stake_tx(stake_tx)
            }
            RpcMethod::GetConstitution => self.backend.get_constitution(),
            RpcMethod::GetGovernance => self.backend.get_governance(),
            RpcMethod::ListProposals => {
                let limit = optional_limit(&req.params, 64)?;
                self.backend.list_proposals(limit)
            }
            RpcMethod::GetProposal => {
                let id = param_u64(&req.params, "id")?;
                self.backend.get_proposal(id)
            }
            RpcMethod::ListOffices => self.backend.list_offices(),
            RpcMethod::ListForumTopics => {
                let limit = optional_limit(&req.params, 64)?;
                self.backend.list_forum_topics(limit)
            }
            RpcMethod::SubmitProposal => {
                let author = param_address(&req.params, "author")?;
                let title = param_string(&req.params, "title")?;
                let summary = param_string(&req.params, "summary")?;
                let kind = param_proposal_kind(&req.params)?;
                let slot = optional_u64(&req.params, "slot", 0)?;
                self.backend
                    .submit_proposal(author, title, summary, kind, slot)
            }
            RpcMethod::DepositProposal => {
                let id = param_u64(&req.params, "id")?;
                let amount = param_u64(&req.params, "amount")?;
                self.backend.deposit_proposal(id, amount)
            }
            RpcMethod::OpenProposalVoting => {
                let id = param_u64(&req.params, "id")?;
                let slot = optional_u64(&req.params, "slot", 0)?;
                self.backend.open_proposal_voting(id, slot)
            }
            RpcMethod::CastGovVote => {
                let id = param_u64(&req.params, "id")?;
                let voter = param_address(&req.params, "voter")?;
                let choice = param_vote_choice(&req.params)?;
                let raw_balance = optional_u64(&req.params, "raw_balance", 0)?;
                let total_supply = optional_u64(&req.params, "total_supply", 1)?;
                self.backend
                    .cast_gov_vote(id, voter, choice, raw_balance, total_supply)
            }
            RpcMethod::TallyProposal => {
                let id = param_u64(&req.params, "id")?;
                self.backend.tally_proposal(id)
            }
            RpcMethod::EnterProposalTimelock => {
                let id = param_u64(&req.params, "id")?;
                let slot = optional_u64(&req.params, "slot", 0)?;
                self.backend.enter_proposal_timelock(id, slot)
            }
            RpcMethod::ExecuteProposal => {
                let id = param_u64(&req.params, "id")?;
                let slot = optional_u64(&req.params, "slot", 0)?;
                self.backend.execute_proposal(id, slot)
            }
            RpcMethod::PostForumTopic => {
                let author = param_address(&req.params, "author")?;
                let title = param_string(&req.params, "title")?;
                let body = param_string(&req.params, "body")?;
                let category = param_topic_category(&req.params)?;
                let slot = optional_u64(&req.params, "slot", 0)?;
                self.backend
                    .post_forum_topic(author, title, body, category, slot)
            }
            RpcMethod::AckConstitution => {
                let address = param_address(&req.params, "address")?;
                let slot = optional_u64(&req.params, "slot", 0)?;
                self.backend.ack_constitution(address, slot)
            }
            RpcMethod::SponsorProposal => {
                let id = param_u64(&req.params, "id")?;
                let who = param_address(&req.params, "who")?;
                self.backend.sponsor_proposal(id, who)
            }
            RpcMethod::AssentProposal => {
                let id = param_u64(&req.params, "id")?;
                let who = param_address(&req.params, "who")?;
                self.backend.assent_proposal(id, who)
            }
        }
    }
}

/// Hex-friendly block JSON for wallets / explorer (hashes as hex strings).
fn block_to_explorer_json(block: &Block) -> Value {
    let id = block.id().to_hex();
    let transactions: Vec<Value> = block.transactions.iter().map(tx_to_explorer_json).collect();
    json!({
        "id": id,
        "header": header_to_explorer_json(&block.header, Some(id)),
        "tx_count": block.transactions.len(),
        "tlt_covenant_count": block.tlt_covenants.len(),
        "account_transfer_count": block.account_transfers.len(),
        "stake_op_count": block.stake_ops.len(),
        "ovl_execution_count": block.ovl_executions.len(),
        "drc_payment_count": block.drc_payments.len(),
        "drc_account_policy_count": block.drc_account_policies.len(),
        "drc_deposit_preauth_count": block.drc_deposit_preauths.len(),
        "transactions": transactions,
    })
}

fn tx_to_explorer_json(tx: &Transaction) -> Value {
    json!({
        "tx_id": tx.tx_id().to_hex(),
        "version": tx.version,
        "inputs": tx.inputs.iter().map(|i| json!({
            "tx_id": i.previous_outpoint.tx_id.to_hex(),
            "index": i.previous_outpoint.index,
        })).collect::<Vec<_>>(),
        "outputs": tx.outputs.iter().map(|o| json!({
            "value": o.value.as_base_units(),
            "address": o.address.to_bech32(),
        })).collect::<Vec<_>>(),
        "nonce": tx.nonce,
        "is_coinbase": tx.inputs.is_empty(),
    })
}

fn covenant_lookup_to_json(lookup: &crate::backend::TltCovenantLookup) -> Value {
    json!({
        "tx_id": lookup.tx_id.to_hex(),
        "status": lookup.status.as_str(),
        "block_id": lookup.block_id.map(|h| h.to_hex()),
        "index": lookup.index,
        "fee": lookup.fee,
        "confirmations": lookup.confirmations,
        "transaction": lookup.transaction.as_ref().map(|tx| {
            serde_json::to_value(tx).unwrap_or(Value::Null)
        }),
    })
}

fn data_commitment_lookup_to_json(lookup: &crate::backend::DataCommitmentLookup) -> Value {
    json!({
        "authorization_id": lookup.authorization_id.to_hex(),
        "status": lookup.status,
        "block_id": lookup.block_id.map(|h| h.to_hex()),
        "index": lookup.index,
        "confirmations": lookup.confirmations,
        "finalized": lookup.finalized,
        "pow_work_met": lookup.pow_work_met,
        "acceptance": lookup.acceptance,
        "lane_enabled": lookup.lane_enabled,
        "canonical_l1": true,
        "lab_record_da": false,
        "authorization": lookup.authorization.as_ref().map(|authorization| {
            serde_json::to_value(authorization).unwrap_or(Value::Null)
        }),
    })
}

fn tx_lookup_to_json(lookup: &crate::backend::TxLookup) -> Value {
    json!({
        "tx_id": lookup.tx_id.to_hex(),
        "status": lookup.status.as_str(),
        "block_id": lookup.block_id.map(|h| h.to_hex()),
        "index": lookup.index,
        "fee": lookup.fee,
        "confirmations": lookup.confirmations,
        "acceptance": lookup.acceptance,
        "transaction": lookup.transaction.as_ref().map(tx_to_explorer_json),
        "merkle_proof": lookup.merkle_proof.as_ref().map(tlt_inclusion_to_json),
    })
}

fn tlt_inclusion_to_json(proof: &crate::backend::TltInclusionProof) -> Value {
    json!({
        "index": proof.index,
        "tx_id": proof.tx_id.to_hex(),
        "siblings": proof.siblings.iter().map(|h| h.to_hex()).collect::<Vec<_>>(),
        "tx_merkle_root": proof.tx_merkle_root.to_hex(),
        "header_tx_root": proof.header_tx_root.to_hex(),
        "header_binds_tx_merkle": proof.header_binds_tx_merkle,
    })
}

fn mempool_entry_to_json(entry: &crate::backend::MempoolEntry) -> Value {
    json!({
        "tx_id": entry.tx_id.to_hex(),
        "fee": entry.fee,
        "transaction": tx_to_explorer_json(&entry.transaction),
    })
}

fn drc_payment_receipt_to_json(receipt: &DrcPaymentReceipt) -> Value {
    let mut receipt_json = json!({
        "version": receipt.version,
        "payment_version": receipt.payment_version,
        "result": receipt.result.as_str(),
        "from": receipt.from.to_bech32(),
        "to": receipt.to.to_bech32(),
        "requested_amount": receipt.requested_amount.as_base_units(),
        "delivered_amount": receipt.delivered_amount.as_base_units(),
        "fee_paid": receipt.fee_paid.as_base_units(),
        "source_tag": receipt.source_tag,
        "destination_tag": receipt.destination_tag,
        "invoice_id": receipt.invoice_id.to_hex(),
    });
    if let Some(cutoff) = receipt.last_valid_blue_score {
        receipt_json
            .as_object_mut()
            .expect("receipt object")
            .insert("last_valid_blue_score".into(), json!(cutoff));
    }
    receipt_json
}

fn node_info_to_json(info: &crate::backend::NodeInfo) -> Value {
    json!({
        "network": info.network,
        "version": info.version,
        "peer_id": info.peer_id,
        "connected_peers": info.connected_peers,
        "tip_count": info.tip_count,
        "mempool_count": info.mempool_count,
        "pow_algorithm": info.pow_algorithm,
        "bits": info.bits,
        "archival": info.archival,
        "hot_window": info.hot_window,
        "allow_fund": info.allow_fund,
        "miner_address": info.miner_address,
        "genesis_hash": info.genesis_hash,
        "chain_id": info.chain_id,
        "min_relay_fee": info.min_relay_fee,
        "trident_header_hash": info.trident_header_hash,
        "artifact_identity": info.artifact_identity,
        "block_zero_commitment": info.block_zero_commitment,
    })
}

/// Optional `{ "limit": N }` / `[N]` / bare number; default when omitted.
fn optional_limit(params: &Value, default: usize) -> Result<usize, RpcError> {
    if params.is_null() {
        return Ok(default);
    }
    if let Some(arr) = params.as_array() {
        if arr.is_empty() {
            return Ok(default);
        }
        return parse_limit_value(&arr[0], default);
    }
    if let Some(obj) = params.as_object() {
        if obj.is_empty() {
            return Ok(default);
        }
        if let Some(v) = obj.get("limit") {
            return parse_limit_value(v, default);
        }
        return Ok(default);
    }
    parse_limit_value(params, default)
}

fn optional_drc_object_kind(params: &Value) -> Result<Option<DrcLedgerObjectKind>, RpcError> {
    let Some(value) = params.as_object().and_then(|object| object.get("kind")) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let value = value
        .as_str()
        .ok_or_else(|| RpcError::InvalidParams("`kind` must be a string".into()))?;
    DrcLedgerObjectKind::parse(value)
        .map(Some)
        .ok_or_else(|| RpcError::InvalidParams(format!("unsupported DRC object kind `{value}`")))
}

fn optional_drc_object_limit(params: &Value) -> Result<usize, RpcError> {
    let Some(value) = params.as_object().and_then(|object| object.get("limit")) else {
        return Ok(50);
    };
    if value.is_null() {
        return Ok(50);
    }
    let limit = value
        .as_u64()
        .or_else(|| value.as_str().and_then(|raw| raw.parse().ok()))
        .ok_or_else(|| RpcError::InvalidParams("`limit` must be u64".into()))?;
    if !(1..=100).contains(&limit) {
        return Err(RpcError::InvalidParams(
            "DRC account-object limit must be 1..=100".into(),
        ));
    }
    Ok(limit as usize)
}

fn optional_string(params: &Value, key: &str) -> Result<Option<String>, RpcError> {
    let Some(value) = params.as_object().and_then(|object| object.get(key)) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .map(|value| Some(value.to_owned()))
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be a string")))
}

fn parse_limit_value(v: &Value, default: usize) -> Result<usize, RpcError> {
    if v.is_null() {
        return Ok(default);
    }
    let n = v
        .as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| RpcError::InvalidParams("`limit` must be u64".into()))?;
    if n == 0 {
        return Ok(default);
    }
    Ok(n.min(10_000) as usize)
}

fn header_to_explorer_json(header: &agora_types::BlockHeader, id: Option<String>) -> Value {
    let mut obj = json!({
        "version": header.version,
        "parents": header.parents.iter().map(|p| p.to_hex()).collect::<Vec<_>>(),
        "timestamp_ms": header.timestamp_ms,
        "bits": header.bits,
        "nonce": header.nonce,
        "tx_root": header.tx_root.to_hex(),
    });
    if let Some(id) = id {
        obj.as_object_mut()
            .expect("object")
            .insert("id".into(), json!(id));
    }
    obj
}

fn single_or_named(params: &Value, key: &str) -> Result<Value, RpcError> {
    if let Some(obj) = params.as_object() {
        return obj
            .get(key)
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams(format!("missing `{key}`")));
    }
    if let Some(arr) = params.as_array() {
        return arr
            .first()
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams(format!("missing `{key}`")));
    }
    // Allow bare value.
    if !params.is_null() {
        return Ok(params.clone());
    }
    Err(RpcError::InvalidParams(format!("missing `{key}`")))
}

/// Accept `{ "tx": {...} }`, `[tx]`, or a bare transaction object.
fn tx_param(params: &Value) -> Result<Value, RpcError> {
    if let Some(obj) = params.as_object() {
        if let Some(tx) = obj.get("tx") {
            return Ok(tx.clone());
        }
        if obj.contains_key("version") && obj.contains_key("outputs") {
            return Ok(params.clone());
        }
        return Err(RpcError::InvalidParams("missing `tx`".into()));
    }
    single_or_named(params, "tx")
}

/// Accept `{ "block": {...} }`, `[block]`, or a bare block object.
fn block_param(params: &Value) -> Result<Value, RpcError> {
    if let Some(obj) = params.as_object() {
        if let Some(block) = obj.get("block") {
            return Ok(block.clone());
        }
        if obj.contains_key("header") {
            return Ok(params.clone());
        }
        return Err(RpcError::InvalidParams("missing `block`".into()));
    }
    single_or_named(params, "block")
}

fn param_hash(params: &Value, key: &str) -> Result<Hash, RpcError> {
    let v = single_or_named(params, key)?;
    parse_hash_value(&v, key)
}

fn optional_hash(params: &Value, key: &str) -> Result<Option<Hash>, RpcError> {
    let Some(value) = params.as_object().and_then(|object| object.get(key)) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    parse_hash_value(value, key).map(Some)
}

fn optional_data_commitment_source(
    params: &Value,
) -> Result<Option<DataCommitmentSource>, RpcError> {
    let Some(value) = params.as_object().and_then(|object| object.get("source")) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|err| RpcError::InvalidParams(format!("invalid DA source: {err}")))
}

fn parse_hash_value(v: &Value, key: &str) -> Result<Hash, RpcError> {
    let s = v
        .as_str()
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be hex string")))?;
    Hash::from_hex(s).ok_or_else(|| RpcError::InvalidParams(format!("invalid hash `{s}`")))
}

fn param_hex_bytes(params: &Value, key: &str) -> Result<Vec<u8>, RpcError> {
    let v = single_or_named(params, key)?;
    let s = v
        .as_str()
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be hex string")))?;
    hex::decode(s.trim_start_matches("0x"))
        .map_err(|_| RpcError::InvalidParams(format!("invalid hex `{key}`")))
}

fn param_address(params: &Value, key: &str) -> Result<Address, RpcError> {
    let v = single_or_named(params, key)?;
    parse_address_value(&v, key)
}

fn parse_address_value(v: &Value, key: &str) -> Result<Address, RpcError> {
    let s = v
        .as_str()
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be bech32 or hex string")))?;
    Address::parse(s).ok_or_else(|| RpcError::InvalidParams(format!("invalid address `{s}`")))
}

fn drc_invoice_params(params: &Value) -> Result<(Address, Hash), RpcError> {
    let (recipient, invoice_id) = if let Some(obj) = params.as_object() {
        let recipient = obj
            .get("recipient")
            .ok_or_else(|| RpcError::InvalidParams("missing `recipient`".into()))?;
        let invoice_id = obj
            .get("invoice_id")
            .ok_or_else(|| RpcError::InvalidParams("missing `invoice_id`".into()))?;
        (recipient, invoice_id)
    } else if let Some(arr) = params.as_array() {
        if arr.len() != 2 {
            return Err(RpcError::InvalidParams(
                "expected `[recipient, invoice_id]`".into(),
            ));
        }
        (&arr[0], &arr[1])
    } else {
        return Err(RpcError::InvalidParams(
            "expected `{recipient, invoice_id}` or `[recipient, invoice_id]`".into(),
        ));
    };
    Ok((
        parse_address_value(recipient, "recipient")?,
        parse_hash_value(invoice_id, "invoice_id")?,
    ))
}

fn drc_ticket_params(params: &Value) -> Result<(Address, u64), RpcError> {
    let (owner, ticket_sequence) = if let Some(obj) = params.as_object() {
        let owner = obj
            .get("owner")
            .ok_or_else(|| RpcError::InvalidParams("missing `owner`".into()))?;
        let ticket_sequence = obj
            .get("ticket_sequence")
            .ok_or_else(|| RpcError::InvalidParams("missing `ticket_sequence`".into()))?;
        (owner, ticket_sequence)
    } else if let Some(arr) = params.as_array() {
        if arr.len() != 2 {
            return Err(RpcError::InvalidParams(
                "expected `[owner, ticket_sequence]`".into(),
            ));
        }
        (&arr[0], &arr[1])
    } else {
        return Err(RpcError::InvalidParams(
            "expected `{owner, ticket_sequence}` or `[owner, ticket_sequence]`".into(),
        ));
    };
    let sequence = ticket_sequence
        .as_u64()
        .or_else(|| ticket_sequence.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| RpcError::InvalidParams("`ticket_sequence` must be u64".into()))?;
    Ok((parse_address_value(owner, "owner")?, sequence))
}

fn drc_deposit_preauth_params(params: &Value) -> Result<(Address, Address), RpcError> {
    let (owner, authorized_source) = if let Some(obj) = params.as_object() {
        let owner = obj
            .get("owner")
            .ok_or_else(|| RpcError::InvalidParams("missing `owner`".into()))?;
        let authorized_source = obj
            .get("authorized_source")
            .ok_or_else(|| RpcError::InvalidParams("missing `authorized_source`".into()))?;
        (owner, authorized_source)
    } else if let Some(arr) = params.as_array() {
        if arr.len() != 2 {
            return Err(RpcError::InvalidParams(
                "expected `[owner, authorized_source]`".into(),
            ));
        }
        (&arr[0], &arr[1])
    } else {
        return Err(RpcError::InvalidParams(
            "expected `{owner, authorized_source}` or `[owner, authorized_source]`".into(),
        ));
    };
    Ok((
        parse_address_value(owner, "owner")?,
        parse_address_value(authorized_source, "authorized_source")?,
    ))
}

fn param_amount(params: &Value, key: &str) -> Result<Amount, RpcError> {
    // Support object `{address, amount}` or array `[address, amount]`.
    let amount_val = if let Some(obj) = params.as_object() {
        obj.get(key)
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams(format!("missing `{key}`")))?
    } else if let Some(arr) = params.as_array() {
        arr.get(1)
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams(format!("missing `{key}`")))?
    } else {
        return Err(RpcError::InvalidParams(format!("missing `{key}`")));
    };

    let units = amount_val
        .as_u64()
        .or_else(|| amount_val.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be u64")))?;
    Ok(Amount::from_base_units(units))
}

fn param_u64(params: &Value, key: &str) -> Result<u64, RpcError> {
    let v = if let Some(obj) = params.as_object() {
        obj.get(key)
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams(format!("missing `{key}`")))?
    } else {
        single_or_named(params, key)?
    };
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be u64")))
}

fn optional_u64(params: &Value, key: &str, default: u64) -> Result<u64, RpcError> {
    Ok(optional_u64_opt(params, key)?.unwrap_or(default))
}

fn optional_u64_opt(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    let Some(obj) = params.as_object() else {
        return Ok(None);
    };
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .map(Some)
            .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be u64"))),
    }
}

fn parse_treasury_id(name: &str) -> Result<agora_types::TreasuryId, RpcError> {
    match name {
        "tlt_security" | "TltSecurity" => Ok(agora_types::TreasuryId::TltSecurity),
        "ovl_builder" | "OvlBuilder" => Ok(agora_types::TreasuryId::OvlBuilder),
        "drc_community" | "DrcCommunity" => Ok(agora_types::TreasuryId::DrcCommunity),
        other => Err(RpcError::InvalidParams(format!(
            "unknown treasury `{other}`"
        ))),
    }
}

fn param_string(params: &Value, key: &str) -> Result<String, RpcError> {
    let v = if let Some(obj) = params.as_object() {
        obj.get(key)
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams(format!("missing `{key}`")))?
    } else {
        return Err(RpcError::InvalidParams(format!("missing `{key}`")));
    };
    v.as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| RpcError::InvalidParams(format!("`{key}` must be string")))
}

fn param_proposal_kind(params: &Value) -> Result<agora_governance::ProposalKind, RpcError> {
    let raw = if let Some(obj) = params.as_object() {
        obj.get("kind")
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams("missing `kind`".into()))?
    } else {
        return Err(RpcError::InvalidParams("missing `kind`".into()));
    };
    serde_json::from_value(raw).map_err(|e| RpcError::InvalidParams(format!("kind: {e}")))
}

fn param_vote_choice(params: &Value) -> Result<agora_governance::VoteChoice, RpcError> {
    let raw = if let Some(obj) = params.as_object() {
        obj.get("choice")
            .cloned()
            .ok_or_else(|| RpcError::InvalidParams("missing `choice`".into()))?
    } else {
        return Err(RpcError::InvalidParams("missing `choice`".into()));
    };
    serde_json::from_value(raw).map_err(|e| RpcError::InvalidParams(format!("choice: {e}")))
}

fn param_topic_category(params: &Value) -> Result<agora_governance::TopicCategory, RpcError> {
    let raw = if let Some(obj) = params.as_object() {
        obj.get("category")
            .cloned()
            .unwrap_or_else(|| json!("discussion"))
    } else {
        json!("discussion")
    };
    serde_json::from_value(raw).map_err(|e| RpcError::InvalidParams(format!("category: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backend::InMemoryBackend, methods::RpcMethod};
    use agora_types::{
        AccountTransfer, Amount, Block, BlockHeader, DrcAcceptedOperationReceipt, DrcAccountPolicy,
        DrcAccountPolicyTx, DrcDepositPreauth, DrcLedgerObject, DrcLedgerObjectDescriptor,
        DrcOperation, DrcPaymentTx, DrcTicketCreateTx, NativeAssetId, OvlExecutionTx, TxOut,
    };

    #[test]
    fn ethereum_methods_are_not_invented_without_an_execution_world() {
        let mut dispatcher = RpcDispatcher::new(InMemoryBackend::default());
        let response = dispatcher.handle(RpcRequest {
            id: Some(json!(7)),
            method: "eth_getBalance".into(),
            params: json!(["0x0000000000000000000000000000000000000001", "latest"]),
        });
        assert_eq!(response.jsonrpc, "2.0");
        assert!(response.result.is_none());
        let error = response.error.expect("missing world");
        assert_eq!(error.code, -32601);
        assert!(error.message.contains("eth_getBalance"));
    }

    #[test]
    fn common_drc_object_and_operation_queries_are_typed_and_closed() {
        let owner = Address([0x31; 20]);
        let source = Address([0x32; 20]);
        let descriptor = DrcLedgerObjectDescriptor::new(DrcLedgerObject::DepositPreauthorization(
            DrcDepositPreauth::new(owner, source),
        ));
        let payment = DrcPaymentTx::unsigned(
            source,
            owner,
            Amount::from_base_units(7),
            Amount::from_base_units(1),
            0,
            Hash::ZERO,
            0,
        );
        let receipt = DrcAcceptedOperationReceipt::new(
            Hash([0x41; 32]),
            Some(9),
            DrcOperation::Payment(payment),
            vec![descriptor.object_id],
        );
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_object(descriptor.clone());
        backend.insert_drc_operation_receipt(receipt.clone());
        let mut rpc = RpcDispatcher::new(backend);

        let object = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcObject".into(),
            params: json!({ "object_id": descriptor.object_id.to_hex() }),
        });
        let object = object.result.unwrap();
        assert_eq!(object["status"], "live");
        assert_eq!(object["object"]["kind"], "deposit_preauthorization");

        let account_objects = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDrcAccountObjects".into(),
            params: json!({
                "account": owner.to_bech32(),
                "kind": "deposit_preauthorization",
                "limit": 1,
            }),
        });
        let account_objects = account_objects.result.unwrap();
        assert_eq!(account_objects["objects"].as_array().unwrap().len(), 1);
        assert_eq!(
            account_objects["objects"][0]["object_id"],
            serde_json::to_value(descriptor.object_id).unwrap()
        );

        let operation = rpc.handle(RpcRequest {
            id: Some(json!(3)),
            method: "agora_getDrcOperation".into(),
            params: json!({ "operation_id": receipt.operation_id.to_hex() }),
        });
        assert_eq!(operation.result.unwrap()["status"], "accepted");

        let transaction = rpc.handle(RpcRequest {
            id: Some(json!(4)),
            method: "agora_getDrcTransaction".into(),
            params: json!({
                "transaction_id": receipt.historical_transaction_id.to_hex()
            }),
        });
        let transaction = transaction.result.unwrap();
        assert_eq!(transaction["status"], "accepted");
        assert_eq!(
            transaction["receipt"]["operation_id"],
            serde_json::to_value(receipt.operation_id).unwrap()
        );

        let offer_kind = rpc.handle(RpcRequest {
            id: Some(json!(5)),
            method: "agora_getDrcAccountObjects".into(),
            params: json!({ "account": owner.to_hex(), "kind": "offer" }),
        });
        assert!(
            offer_kind.result.is_some(),
            "offer is a closed ledger-object kind"
        );
        for kind in ["evm", "contract", "bytecode", "hook"] {
            let rejected = rpc.handle(RpcRequest {
                id: Some(json!(5)),
                method: "agora_getDrcAccountObjects".into(),
                params: json!({ "account": owner.to_hex(), "kind": kind }),
            });
            assert_eq!(rejected.error.unwrap().code, -32602, "{kind}");
        }
        for limit in [0, 101] {
            let rejected = rpc.handle(RpcRequest {
                id: Some(json!(6)),
                method: "agora_getDrcAccountObjects".into(),
                params: json!({ "account": owner.to_hex(), "limit": limit }),
            });
            assert_eq!(rejected.error.unwrap().code, -32602, "{limit}");
        }
        let malformed_cursor = rpc.handle(RpcRequest {
            id: Some(json!(7)),
            method: "agora_getDrcAccountObjects".into(),
            params: json!({ "account": owner.to_hex(), "cursor": "not-a-cursor" }),
        });
        assert_eq!(malformed_cursor.error.unwrap().code, -32602);

        for (method, key, value) in [
            ("agora_getDrcObject", "object_id", "bad"),
            ("agora_getDrcOperation", "operation_id", "bad"),
            ("agora_getDrcTransaction", "transaction_id", "bad"),
        ] {
            let mut params = serde_json::Map::new();
            params.insert(key.into(), json!(value));
            let rejected = rpc.handle(RpcRequest {
                id: Some(json!(8)),
                method: method.into(),
                params: Value::Object(params),
            });
            assert_eq!(rejected.error.unwrap().code, -32602, "{method}");
        }
    }

    #[test]
    fn rpc_fails_closed_on_drc_execution_shapes_and_keeps_ovl_route() {
        let mut rpc = RpcDispatcher::new(InMemoryBackend::new());

        let missing = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_submitDrcExecution".into(),
            params: json!({}),
        });
        assert_eq!(missing.error.unwrap().code, -32601);

        let transfer = AccountTransfer::unsigned(
            NativeAssetId::DRC,
            Address([1; 20]),
            Address([2; 20]),
            Amount::from_base_units(1),
            0,
        );
        let mut transfer_json = serde_json::to_value(transfer).unwrap();
        transfer_json["data"] = json!([0x60, 0x00]);
        let smuggled = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_submitAccountTransfer".into(),
            params: json!({ "transfer": transfer_json }),
        });
        assert_eq!(smuggled.error.unwrap().code, -32602);

        let execution = OvlExecutionTx::unsigned(
            Address([3; 20]),
            Address([4; 20]),
            Amount::ZERO,
            21_000,
            1,
            0,
            vec![],
        );
        let mut execution_json = serde_json::to_value(&execution).unwrap();
        execution_json["asset"] = json!("DRC");
        let selected_drc = rpc.handle(RpcRequest {
            id: Some(json!(3)),
            method: "agora_submitOvlExecution".into(),
            params: json!({ "execution": execution_json }),
        });
        assert_eq!(selected_drc.error.unwrap().code, -32602);

        let ovl = rpc.handle(RpcRequest {
            id: Some(json!(4)),
            method: "agora_submitOvlExecution".into(),
            params: json!({ "execution": execution }),
        });
        assert_eq!(ovl.error.unwrap().code, -32001);
    }

    #[test]
    fn tips_balance_submit_fund() {
        let mut backend = InMemoryBackend::new();
        let genesis = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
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
        };
        let genesis_id = genesis.id();
        backend.insert_block(genesis);

        let mut rpc = RpcDispatcher::new(backend);
        let tips = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDagTips".into(),
            params: json!([]),
        });
        assert_eq!(tips.result.unwrap(), json!([genesis_id.to_hex()]));

        let addr = Address::from_hex("aabbccddeeff00112233445566778899aabbccdd").unwrap();
        let funded = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_fundAddress".into(),
            params: json!({"address": addr.to_bech32(), "amount": 500u64}),
        });
        let funded_res = funded.result.unwrap();
        assert_eq!(funded_res["balance"], json!(500));
        assert_eq!(funded_res["address"], json!(addr.to_bech32()));

        let bal = rpc.handle(RpcRequest {
            id: None,
            method: "agora_getBalance".into(),
            params: json!([addr.to_hex()]), // hex still accepted
        });
        let bal_res = bal.result.unwrap();
        assert_eq!(bal_res["balance"], json!(500));
        assert_eq!(bal_res["address"], json!(addr.to_bech32()));

        rpc.backend_mut().set_ovl_account(addr, 7, 2);
        rpc.backend_mut().set_drc_account(addr, 9, 3);
        let accounts = rpc.handle(RpcRequest {
            id: Some(json!(22)),
            method: "agora_getAccountBalances".into(),
            params: json!({"address": addr.to_bech32()}),
        });
        let accounts_res = accounts.result.unwrap();
        assert_eq!(accounts_res["address"], json!(addr.to_bech32()));
        assert_eq!(accounts_res["tlt"]["balance"], json!(500));
        assert_eq!(accounts_res["ovl"], json!({"balance": 7, "nonce": 2}));
        assert_eq!(accounts_res["drc"], json!({"balance": 9, "nonce": 3}));

        let utxos = rpc.handle(RpcRequest {
            id: Some(json!(21)),
            method: "agora_getUtxos".into(),
            params: json!({"address": addr.to_bech32()}),
        });
        let utxo_list = utxos.result.unwrap()["utxos"].as_array().unwrap().clone();
        assert_eq!(utxo_list.len(), 1);
        assert_eq!(utxo_list[0]["value"], json!(500));
        assert_eq!(utxo_list[0]["index"], json!(0));

        let tx = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(1),
                address: addr,
            }],
            1,
        );
        let submitted = rpc.handle(RpcRequest {
            id: Some(json!(3)),
            method: "agora_submitTransaction".into(),
            params: json!(tx.clone()),
        });
        let tx_id = submitted.result.unwrap()["tx_id"]
            .as_str()
            .unwrap()
            .to_string();

        let pending = rpc.handle(RpcRequest {
            id: Some(json!(31)),
            method: "agora_getTransaction".into(),
            params: json!({"tx_id": tx_id}),
        });
        let pending_res = pending.result.unwrap();
        assert_eq!(pending_res["status"], json!("pending"));
        assert!(pending_res["transaction"].is_object());
        assert!(pending_res["merkle_proof"].is_null());

        let pool = rpc.handle(RpcRequest {
            id: Some(json!(311)),
            method: "agora_getMempool".into(),
            params: json!([]),
        });
        let pool_res = pool.result.unwrap();
        assert_eq!(pool_res["count"], json!(1));
        assert_eq!(pool_res["transactions"][0]["tx_id"], json!(tx_id));

        let info = rpc.handle(RpcRequest {
            id: Some(json!(312)),
            method: "agora_getNodeInfo".into(),
            params: json!([]),
        });
        let info_res = info.result.unwrap();
        assert_eq!(info_res["network"], json!("dev"));
        assert_eq!(info_res["tip_count"], json!(1));
        assert_eq!(info_res["mempool_count"], json!(1));
        assert_eq!(info_res["archival"], json!(true));
        assert_eq!(info_res["genesis_hash"], json!(genesis_id.to_hex()));

        let supply = rpc.handle(RpcRequest {
            id: Some(json!(313)),
            method: "agora_getNativeAssetSupply".into(),
            params: json!({"asset": "DRC"}),
        });
        let supply_res = supply.result.unwrap();
        assert_eq!(supply_res["asset"], json!("DRC"));
        assert_eq!(supply_res["burned_supply"], json!("0"));
        assert_eq!(supply_res["net_supply"], json!("0"));

        let invalid_supply = rpc.handle(RpcRequest {
            id: Some(json!(314)),
            method: "agora_getNativeAssetSupply".into(),
            params: json!({"asset": "USD"}),
        });
        assert_eq!(invalid_supply.error.unwrap().code, -32602);

        let unknown = rpc.handle(RpcRequest {
            id: Some(json!(32)),
            method: "agora_getTransaction".into(),
            params: json!({"tx_id": Hash::ZERO.to_hex()}),
        });
        let unknown_res = unknown.result.unwrap();
        assert_eq!(unknown_res["status"], json!("unknown"));
        assert!(unknown_res["merkle_proof"].is_null());

        let mined = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![genesis_id],
                timestamp_ms: 1,
                bits: 0,
                nonce: 1,
                tx_root: Block::compute_tx_root(std::slice::from_ref(&tx)),
            },
            transactions: vec![tx],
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
        let mined_id = mined.id();
        let mined_tx_root = mined.header.tx_root;
        rpc.backend_mut().insert_block(mined);

        let confirmed = rpc.handle(RpcRequest {
            id: Some(json!(33)),
            method: "agora_getTransaction".into(),
            params: json!({"tx_id": tx_id}),
        });
        let confirmed_res = confirmed.result.unwrap();
        assert_eq!(confirmed_res["status"], json!("confirmed"));
        assert_eq!(confirmed_res["block_id"], json!(mined_id.to_hex()));
        assert_eq!(confirmed_res["index"], json!(0));
        assert_eq!(confirmed_res["confirmations"], json!(1));
        assert_eq!(confirmed_res["merkle_proof"]["index"], json!(0));
        assert_eq!(confirmed_res["merkle_proof"]["tx_id"], json!(tx_id));
        assert_eq!(
            confirmed_res["merkle_proof"]["tx_merkle_root"],
            json!(mined_tx_root.to_hex())
        );
        assert_eq!(
            confirmed_res["merkle_proof"]["header_tx_root"],
            json!(mined_tx_root.to_hex())
        );
        assert_eq!(
            confirmed_res["merkle_proof"]["header_binds_tx_merkle"],
            json!(true)
        );

        // Child tip → parent tx gains a confirmation.
        let child = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![mined_id],
                timestamp_ms: 2,
                bits: 0,
                nonce: 2,
                tx_root: Block::compute_tx_root(&[]),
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
        };
        rpc.backend_mut().insert_block(child);
        let deeper = rpc.handle(RpcRequest {
            id: Some(json!(34)),
            method: "agora_getTransaction".into(),
            params: json!({"tx_id": tx_id}),
        });
        assert_eq!(deeper.result.unwrap()["confirmations"], json!(2));

        let block = rpc.handle(RpcRequest {
            id: Some(json!(4)),
            method: "agora_getBlock".into(),
            params: json!([genesis_id.to_hex()]),
        });
        let result = block.result.unwrap();
        assert_eq!(result["id"], json!(genesis_id.to_hex()));
        assert!(result["header"]["parents"].as_array().unwrap().is_empty());
        assert_eq!(result["tx_count"], json!(0));
        assert!(result["transactions"].as_array().unwrap().is_empty());
    }

    #[test]
    fn get_transaction_serves_pairwise_merkle_proof_for_indexed_leaves() {
        use agora_types::{tlt_tx_merkle_root, verify_tlt_tx_merkle, TltTxMerkleProof};
        let first = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(1),
                address: Address::ZERO,
            }],
            1,
        );
        let second = Transaction::unsigned(
            1,
            vec![],
            vec![TxOut {
                value: Amount::from_base_units(2),
                address: Address::ZERO,
            }],
            2,
        );
        let txs = vec![first.clone(), second.clone()];
        let merkle = tlt_tx_merkle_root(&txs.iter().map(Transaction::tx_id).collect::<Vec<_>>());
        let block = Block::utxo(
            BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 1,
                bits: 0,
                nonce: 1,
                tx_root: merkle,
            },
            txs,
        );
        let mut backend = InMemoryBackend::new();
        backend.insert_block(block);
        let mut rpc = RpcDispatcher::new(backend);
        let result = rpc
            .handle(RpcRequest {
                id: Some(json!(1)),
                method: "agora_getTransaction".into(),
                params: json!({ "tx_id": second.tx_id().to_hex() }),
            })
            .result
            .unwrap();
        assert_eq!(result["status"], json!("confirmed"));
        assert_eq!(result["index"], json!(1));
        assert_eq!(
            result["merkle_proof"]["tx_id"],
            json!(second.tx_id().to_hex())
        );
        assert_eq!(
            result["merkle_proof"]["tx_merkle_root"],
            json!(merkle.to_hex())
        );
        assert_eq!(
            result["merkle_proof"]["siblings"],
            json!([first.tx_id().to_hex()])
        );
        assert_eq!(
            result["merkle_proof"]["header_binds_tx_merkle"],
            json!(true)
        );
        assert!(verify_tlt_tx_merkle(
            &merkle,
            &TltTxMerkleProof {
                index: 1,
                tx_id: second.tx_id(),
                siblings: vec![first.tx_id()],
            }
        ));
    }

    #[test]
    fn drc_payment_queries_serialize_exact_receipts_and_isolate_invoices() {
        let payment = DrcPaymentTx::unsigned_v2(
            Address([1; 20]),
            Address([2; 20]),
            Amount::from_base_units(300),
            Amount::from_base_units(7),
            42,
            Some(84),
            Hash([9; 32]),
            5,
        );
        let receipt = DrcPaymentReceipt::delivered_exact(&payment);
        let payment_id = receipt.payment_id;
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_payment_receipt(receipt);
        let second_payment = DrcPaymentTx::unsigned_v2(
            Address([3; 20]),
            Address([4; 20]),
            Amount::from_base_units(500),
            Amount::from_base_units(8),
            43,
            None,
            payment.invoice_id,
            6,
        );
        let second_receipt = DrcPaymentReceipt::delivered_exact(&second_payment);
        let second_payment_id = second_receipt.payment_id;
        backend.insert_drc_payment_receipt(second_receipt);
        let mut rpc = RpcDispatcher::new(backend);

        let settled = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcPayment".into(),
            params: json!({ "payment_id": payment_id.to_hex() }),
        });
        assert_eq!(
            settled.result.unwrap(),
            json!({
                "payment_id": payment_id.to_hex(),
                "status": "settled",
                "receipt": {
                    "version": 1,
                    "payment_version": 2,
                    "result": "delivered_exact",
                    "from": payment.from.to_bech32(),
                    "to": payment.to.to_bech32(),
                    "requested_amount": 300,
                    "delivered_amount": 300,
                    "fee_paid": 7,
                    "source_tag": 84,
                    "destination_tag": 42,
                    "invoice_id": payment.invoice_id.to_hex(),
                }
            })
        );

        let by_invoice = rpc.handle(RpcRequest {
            id: Some(json!(11)),
            method: "agora_getDrcPaymentByInvoice".into(),
            params: json!({
                "recipient": payment.to.to_hex(),
                "invoice_id": payment.invoice_id.to_hex(),
            }),
        });
        let by_invoice_result = by_invoice.result.unwrap();
        assert_eq!(by_invoice_result["recipient"], payment.to.to_bech32());
        assert_eq!(by_invoice_result["invoice_id"], payment.invoice_id.to_hex());
        assert_eq!(by_invoice_result["payment_id"], payment_id.to_hex());
        assert_eq!(by_invoice_result["status"], "settled");
        assert_eq!(by_invoice_result["receipt"]["source_tag"], 84);
        assert_eq!(by_invoice_result["receipt"]["destination_tag"], 42);
        assert!(by_invoice_result["receipt"].get("signature").is_none());
        assert!(by_invoice_result["receipt"].get("public_key").is_none());

        let same_invoice_other_recipient = rpc.handle(RpcRequest {
            id: Some(json!(12)),
            method: "agora_getDrcPaymentByInvoice".into(),
            params: json!([
                second_payment.to.to_bech32(),
                second_payment.invoice_id.to_hex()
            ]),
        });
        let other_result = same_invoice_other_recipient.result.unwrap();
        assert_eq!(other_result["payment_id"], second_payment_id.to_hex());
        assert_eq!(other_result["receipt"]["to"], second_payment.to.to_bech32());
        assert_eq!(other_result["receipt"]["source_tag"], Value::Null);
        assert_eq!(other_result["receipt"]["destination_tag"], 43);
        assert_ne!(other_result["payment_id"], by_invoice_result["payment_id"]);

        let unknown_id = Hash([3; 32]);
        let unknown = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDrcPayment".into(),
            params: json!([unknown_id.to_hex()]),
        });
        assert_eq!(
            unknown.result.unwrap(),
            json!({
                "payment_id": unknown_id.to_hex(),
                "status": "unknown",
                "receipt": null,
            })
        );

        let wrong_recipient = Address([5; 20]);
        let unknown_invoice = rpc.handle(RpcRequest {
            id: Some(json!(21)),
            method: "agora_getDrcPaymentByInvoice".into(),
            params: json!({
                "recipient": wrong_recipient.to_bech32(),
                "invoice_id": payment.invoice_id.to_hex(),
            }),
        });
        assert_eq!(
            unknown_invoice.result.unwrap(),
            json!({
                "recipient": wrong_recipient.to_bech32(),
                "invoice_id": payment.invoice_id.to_hex(),
                "payment_id": null,
                "status": "unknown",
                "receipt": null,
            })
        );

        let absent_invoice = Hash([6; 32]);
        let absent = rpc.handle(RpcRequest {
            id: Some(json!(22)),
            method: "agora_getDrcPaymentByInvoice".into(),
            params: json!({
                "recipient": payment.to.to_bech32(),
                "invoice_id": absent_invoice.to_hex(),
            }),
        });
        assert_eq!(absent.result.unwrap()["status"], "unknown");

        let no_invoice = rpc.handle(RpcRequest {
            id: Some(json!(23)),
            method: "agora_getDrcPaymentByInvoice".into(),
            params: json!({
                "recipient": payment.to.to_bech32(),
                "invoice_id": Hash::ZERO.to_hex(),
            }),
        });
        let no_invoice_result = no_invoice.result.unwrap();
        assert_eq!(no_invoice_result["status"], "unknown");
        assert_eq!(no_invoice_result["payment_id"], Value::Null);
        assert_eq!(no_invoice_result["receipt"], Value::Null);

        for malformed in ["abcd".to_string(), "g".repeat(64)] {
            let response = rpc.handle(RpcRequest {
                id: Some(json!(3)),
                method: "agora_getDrcPayment".into(),
                params: json!({ "payment_id": malformed }),
            });
            let error = response.error.unwrap();
            assert_eq!(error.code, -32602);
            assert!(error.message.contains("invalid hash"));
        }

        for params in [
            json!({
                "recipient": "abcd",
                "invoice_id": payment.invoice_id.to_hex(),
            }),
            json!({
                "recipient": payment.to.to_bech32(),
                "invoice_id": "abcd",
            }),
            json!([payment.to.to_bech32()]),
            json!({
                "recipient": payment.to.to_bech32(),
                "invoice_id": 7,
            }),
        ] {
            let response = rpc.handle(RpcRequest {
                id: Some(json!(4)),
                method: "agora_getDrcPaymentByInvoice".into(),
                params,
            });
            assert_eq!(response.error.unwrap().code, -32602);
        }
    }

    #[test]
    fn drc_payment_v4_receipt_includes_last_valid_blue_score_only_when_committed() {
        let payment = DrcPaymentTx::unsigned_v4(
            Address([1; 20]),
            Address([2; 20]),
            Amount::from_base_units(100),
            Amount::from_base_units(2),
            Some(0),
            None,
            Hash([4; 32]),
            0,
            Some(99),
        );
        let receipt = DrcPaymentReceipt::delivered_exact(&payment);
        let payment_id = receipt.payment_id;
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_payment_receipt(receipt);
        let mut rpc = RpcDispatcher::new(backend);
        let response = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcPayment".into(),
            params: json!({ "payment_id": payment_id.to_hex() }),
        });
        let result = response.result.unwrap();
        assert_eq!(result["receipt"]["last_valid_blue_score"], 99);
        assert_eq!(result["receipt"]["payment_version"], 4);

        let legacy_receipt = DrcPaymentReceipt::delivered_exact(&DrcPaymentTx::unsigned_v3(
            Address([3; 20]),
            Address([4; 20]),
            Amount::from_base_units(1),
            Amount::ZERO,
            None,
            None,
            Hash::ZERO,
            0,
        ));
        let legacy_id = legacy_receipt.payment_id;
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_payment_receipt(legacy_receipt);
        let mut rpc = RpcDispatcher::new(backend);
        let response = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDrcPayment".into(),
            params: json!({ "payment_id": legacy_id.to_hex() }),
        });
        assert!(response.result.unwrap()["receipt"]
            .get("last_valid_blue_score")
            .is_none());
    }

    #[test]
    fn drc_account_policy_rpc_handles_known_unknown_and_malformed_params() {
        let known = Address([7; 20]);
        let unknown = Address([8; 20]);
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_account_policy(
            known,
            DrcAccountPolicy {
                version: agora_types::DRC_ACCOUNT_POLICY_STATE_VERSION,
                require_destination_tag: true,
                deposit_auth_required: true,
                master_key_disabled: false,
            },
            9,
        );
        let mut rpc = RpcDispatcher::new(backend);

        let response = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcAccountPolicy".into(),
            params: json!({ "account": known.to_hex() }),
        });
        assert_eq!(
            response.result.unwrap(),
            json!({
                "account": known.to_bech32(),
                "status": "known",
                "policy": {
                    "version": agora_types::DRC_ACCOUNT_POLICY_STATE_VERSION,
                    "require_destination_tag": true,
                    "deposit_auth_required": true,
                    "master_key_disabled": false,
                },
                "account_nonce": 9,
            })
        );

        let response = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDrcAccountPolicy".into(),
            params: json!([unknown.to_bech32()]),
        });
        assert_eq!(
            response.result.unwrap(),
            json!({
                "account": unknown.to_bech32(),
                "status": "unknown",
                "policy": null,
                "account_nonce": null,
            })
        );

        for params in [json!({}), json!({"account": 7}), json!({"account": "abcd"})] {
            let response = rpc.handle(RpcRequest {
                id: Some(json!(3)),
                method: "agora_getDrcAccountPolicy".into(),
                params,
            });
            assert_eq!(response.error.unwrap().code, -32602);
        }

        let malformed_submit = rpc.handle(RpcRequest {
            id: Some(json!(4)),
            method: "agora_submitDrcAccountPolicy".into(),
            params: json!({ "policy": { "version": 1 } }),
        });
        assert_eq!(malformed_submit.error.unwrap().code, -32602);

        let valid =
            DrcAccountPolicyTx::set_require_destination_tag(known, Amount::from_base_units(1), 9);
        let rejected = rpc.handle(RpcRequest {
            id: Some(json!(5)),
            method: "agora_submitDrcAccountPolicy".into(),
            params: json!({ "policy": valid }),
        });
        assert_eq!(rejected.error.unwrap().code, -32001);
    }

    #[test]
    fn drc_deposit_preauth_rpc_handles_known_unknown_and_malformed_params() {
        let owner = Address([7; 20]);
        let source = Address([8; 20]);
        let unknown_source = Address([9; 20]);
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_deposit_preauth(
            owner,
            source,
            crate::backend::DrcDepositPreauthStatus {
                preauthorized: true,
                deposit_auth_required: true,
                deposit_authorized: true,
            },
        );
        let mut rpc = RpcDispatcher::new(backend);

        let known = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcDepositPreauth".into(),
            params: json!({
                "owner": owner.to_hex(),
                "authorized_source": source.to_bech32(),
            }),
        });
        assert_eq!(
            known.result.unwrap(),
            json!({
                "owner": owner.to_bech32(),
                "authorized_source": source.to_bech32(),
                "status": "known",
                "preauthorized": true,
                "deposit_auth_required": true,
                "deposit_authorized": true,
            })
        );

        let unknown = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDrcDepositPreauth".into(),
            params: json!([owner.to_bech32(), unknown_source.to_hex()]),
        });
        assert_eq!(
            unknown.result.unwrap(),
            json!({
                "owner": owner.to_bech32(),
                "authorized_source": unknown_source.to_bech32(),
                "status": "unknown",
                "preauthorized": null,
                "deposit_auth_required": null,
                "deposit_authorized": null,
            })
        );

        for params in [
            json!({}),
            json!({"owner": owner.to_hex()}),
            json!({"owner": 7, "authorized_source": source.to_hex()}),
            json!({"owner": owner.to_hex(), "authorized_source": "abcd"}),
            json!([owner.to_hex()]),
        ] {
            let response = rpc.handle(RpcRequest {
                id: Some(json!(3)),
                method: "agora_getDrcDepositPreauth".into(),
                params,
            });
            assert_eq!(response.error.unwrap().code, -32602);
        }

        let malformed_submit = rpc.handle(RpcRequest {
            id: Some(json!(4)),
            method: "agora_submitDrcDepositPreauth".into(),
            params: json!({ "preauth": { "version": 1 } }),
        });
        assert_eq!(malformed_submit.error.unwrap().code, -32602);

        let valid = DrcDepositPreauthTx::authorize(owner, source, Amount::from_base_units(1), 9);
        let rejected = rpc.handle(RpcRequest {
            id: Some(json!(5)),
            method: "agora_submitDrcDepositPreauth".into(),
            params: json!({ "preauth": valid }),
        });
        assert_eq!(rejected.error.unwrap().code, -32001);
    }

    #[test]
    fn drc_ticket_rpc_handles_live_unknown_malformed_and_submit_rejection() {
        let owner = Address([0x11; 20]);
        let other = Address([0x12; 20]);
        let mut backend = InMemoryBackend::new();
        backend.insert_drc_live_ticket(owner, 7);
        let mut rpc = RpcDispatcher::new(backend);

        let live = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcTicket".into(),
            params: json!({
                "owner": owner.to_hex(),
                "ticket_sequence": 7,
            }),
        });
        let live_result = live.result.unwrap();
        assert_eq!(live_result["status"], "live");
        assert_eq!(live_result["ticket_sequence"], 7);
        assert_eq!(live_result["owner"], owner.to_bech32());
        assert!(live_result.get("private_key").is_none());
        assert!(live_result.as_object().unwrap().len() <= 3);

        let unknown = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDrcTicket".into(),
            params: json!([owner.to_bech32(), 8]),
        });
        assert_eq!(unknown.result.unwrap()["status"], "unknown");

        let consumed = rpc.handle(RpcRequest {
            id: Some(json!(3)),
            method: "agora_getDrcTicket".into(),
            params: json!({
                "owner": owner.to_hex(),
                "ticket_sequence": 99,
            }),
        });
        assert_eq!(consumed.result.unwrap()["status"], "unknown");

        for params in [
            json!({}),
            json!({"owner": owner.to_hex()}),
            json!({"owner": "not-an-address", "ticket_sequence": 1}),
            json!({"owner": owner.to_hex(), "ticket_sequence": "x"}),
            json!([owner.to_hex()]),
        ] {
            let response = rpc.handle(RpcRequest {
                id: Some(json!(4)),
                method: "agora_getDrcTicket".into(),
                params,
            });
            assert_eq!(response.error.unwrap().code, -32602);
        }

        let zero_owner = rpc.handle(RpcRequest {
            id: Some(json!(5)),
            method: "agora_getDrcTicket".into(),
            params: json!({
                "owner": Address::ZERO.to_hex(),
                "ticket_sequence": 1,
            }),
        });
        assert_eq!(zero_owner.error.unwrap().code, -32602);

        let malformed_submit = rpc.handle(RpcRequest {
            id: Some(json!(6)),
            method: "agora_submitDrcTicketCreate".into(),
            params: json!({ "ticket_create": { "version": 1 } }),
        });
        assert_eq!(malformed_submit.error.unwrap().code, -32602);

        let valid = DrcTicketCreateTx::unsigned(other, Amount::from_base_units(1), 0);
        let rejected = rpc.handle(RpcRequest {
            id: Some(json!(7)),
            method: "agora_submitDrcTicketCreate".into(),
            params: json!({ "ticket_create": valid }),
        });
        assert_eq!(rejected.error.unwrap().code, -32001);
        assert!(RpcMethod::parse("agora_getDrcTicket").is_some());
        assert!(RpcMethod::parse("agora_submitDrcTicketCreate").is_some());
    }

    #[test]
    fn civic_constitution_and_text_proposal() {
        let mut rpc = RpcDispatcher::new(InMemoryBackend::new());
        let constitution = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getConstitution".into(),
            params: json!([]),
        });
        let c = constitution.result.unwrap();
        assert_eq!(c["id"], json!("constitution-v1"));
        assert!(c["content_hash"].as_str().unwrap().len() == 64);

        let author = Address::from_hex("aabbccddeeff00112233445566778899aabbccdd").unwrap();
        let submitted = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_submitProposal".into(),
            params: json!({
                "author": author.to_bech32(),
                "title": "Signal",
                "summary": "hello ecclesia",
                "kind": { "type": "text_signal" },
                "slot": 1u64,
            }),
        });
        let pid = submitted.result.unwrap()["proposal_id"].as_u64().unwrap();
        assert_eq!(pid, 1);

        let min_deposit = rpc
            .handle(RpcRequest {
                id: Some(json!(3)),
                method: "agora_getGovernance".into(),
                params: json!([]),
            })
            .result
            .unwrap()["params"]["min_deposit"]
            .as_u64()
            .unwrap();
        rpc.handle(RpcRequest {
            id: Some(json!(4)),
            method: "agora_depositProposal".into(),
            params: json!({ "id": pid, "amount": min_deposit }),
        });
        rpc.handle(RpcRequest {
            id: Some(json!(5)),
            method: "agora_openProposalVoting".into(),
            params: json!({ "id": pid, "slot": 2u64 }),
        });
        let voter = Address::from_hex("11223344556677889900aabbccddeeff00112233").unwrap();
        let voted = rpc.handle(RpcRequest {
            id: Some(json!(6)),
            method: "agora_castGovVote".into(),
            params: json!({
                "id": pid,
                "voter": voter.to_bech32(),
                "choice": "yes",
                "raw_balance": 10_000u64,
                "total_supply": 10_000u64,
            }),
        });
        assert_eq!(voted.result.unwrap()["voted"], json!(true));

        let listed = rpc.handle(RpcRequest {
            id: Some(json!(7)),
            method: "agora_listProposals".into(),
            params: json!({ "limit": 8 }),
        });
        assert_eq!(listed.result.unwrap()["count"], json!(1));

        let offices = rpc.handle(RpcRequest {
            id: Some(json!(8)),
            method: "agora_listOffices".into(),
            params: json!([]),
        });
        assert!(offices.result.unwrap()["offices"].as_array().unwrap().len() >= 27);
    }

    #[test]
    fn get_drc_escrow_invalid_params_and_point_queries() {
        let mut backend = InMemoryBackend::new();
        let genesis = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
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
        };
        backend.insert_block(genesis);
        let mut rpc = RpcDispatcher::new(backend);
        let bad = rpc.handle(RpcRequest {
            id: Some(json!(90)),
            method: "agora_getDrcEscrow".into(),
            params: json!({"escrow_id": "not-a-hash"}),
        });
        assert_eq!(bad.error.as_ref().unwrap().code, -32602);
        let zero = rpc.handle(RpcRequest {
            id: Some(json!(91)),
            method: "agora_getDrcEscrow".into(),
            params: json!({"escrow_id": Hash::ZERO.to_hex()}),
        });
        assert_eq!(zero.error.as_ref().unwrap().code, -32602);
        let unknown = rpc.handle(RpcRequest {
            id: Some(json!(92)),
            method: "agora_getDrcEscrow".into(),
            params: json!({"escrow_id": Hash([7; 32]).to_hex()}),
        });
        assert_eq!(unknown.result.unwrap()["status"], json!("unknown"));
        let receipt = rpc.handle(RpcRequest {
            id: Some(json!(93)),
            method: "agora_getDrcEscrowReceipt".into(),
            params: json!({"escrow_id": Hash([8; 32]).to_hex()}),
        });
        assert_eq!(receipt.result.unwrap()["status"], json!("unknown"));
    }

    #[test]
    fn submit_drc_escrow_malformed_structure_returns_invalid_params() {
        let mut backend = InMemoryBackend::new();
        let genesis = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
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
        };
        backend.insert_block(genesis);
        let mut rpc = RpcDispatcher::new(backend);
        let bad = rpc.handle(RpcRequest {
            id: Some(json!(94)),
            method: "agora_submitDrcEscrowCreate".into(),
            params: json!({"owner": "not-an-address"}),
        });
        assert_eq!(bad.error.as_ref().unwrap().code, -32602);
        let invoice = rpc.handle(RpcRequest {
            id: Some(json!(95)),
            method: "agora_submitDrcEscrowCreate".into(),
            params: json!({
                "version": 1,
                "owner": agora_types::Address([1;20]).to_bech32(),
                "recipient": agora_types::Address([2;20]).to_bech32(),
                "amount": "1",
                "fee": "1",
                "invoice_id": Hash([9;32]).to_hex(),
                "cancel_after_blue_score": 10,
                "nonce": 0,
                "public_key": "",
                "signature": ""
            }),
        });
        assert_eq!(invoice.error.as_ref().unwrap().code, -32602);
    }

    #[test]
    fn get_drc_check_query_malformed_and_unknown() {
        let mut backend = InMemoryBackend::new();
        let genesis = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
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
        };
        backend.insert_block(genesis);
        let mut rpc = RpcDispatcher::new(backend);
        let bad = rpc.handle(RpcRequest {
            id: Some(json!(96)),
            method: "agora_getDrcCheck".into(),
            params: json!({"check_id": "not-a-hash"}),
        });
        assert_eq!(bad.error.as_ref().unwrap().code, -32602);
        let zero = rpc.handle(RpcRequest {
            id: Some(json!(97)),
            method: "agora_getDrcCheck".into(),
            params: json!({"check_id": Hash::ZERO.to_hex()}),
        });
        assert_eq!(zero.error.as_ref().unwrap().code, -32602);
        let unknown = rpc.handle(RpcRequest {
            id: Some(json!(98)),
            method: "agora_getDrcCheck".into(),
            params: json!({"check_id": Hash([7; 32]).to_hex()}),
        });
        assert_eq!(unknown.result.unwrap()["status"], json!("unknown"));
        let receipt = rpc.handle(RpcRequest {
            id: Some(json!(99)),
            method: "agora_getDrcCheckReceipt".into(),
            params: json!({"check_id": Hash([8; 32]).to_hex()}),
        });
        assert_eq!(receipt.result.unwrap()["status"], json!("unknown"));
    }

    #[test]
    fn submit_drc_check_malformed_structure_returns_invalid_params() {
        let mut backend = InMemoryBackend::new();
        let genesis = Block {
            header: BlockHeader {
                version: 1,
                parents: vec![],
                timestamp_ms: 0,
                bits: 0,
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
        };
        backend.insert_block(genesis);
        let mut rpc = RpcDispatcher::new(backend);
        let bad = rpc.handle(RpcRequest {
            id: Some(json!(100)),
            method: "agora_submitDrcCheckCreate".into(),
            params: json!({"owner": "not-an-address"}),
        });
        assert_eq!(bad.error.as_ref().unwrap().code, -32602);
        let bounds = rpc.handle(RpcRequest {
            id: Some(json!(101)),
            method: "agora_submitDrcCheckCreate".into(),
            params: json!({
                "version": 1,
                "owner": agora_types::Address([1;20]).to_bech32(),
                "destination": agora_types::Address([2;20]).to_bech32(),
                "amount": "1",
                "fee": "1",
                "invoice_id": Hash([9;32]).to_hex(),
                "expires_after_blue_score": 0,
                "nonce": 0,
                "public_key": "",
                "signature": ""
            }),
        });
        assert_eq!(bounds.error.as_ref().unwrap().code, -32602);
        let bad_cash = rpc.handle(RpcRequest {
            id: Some(json!(102)),
            method: "agora_submitDrcCheckCash".into(),
            params: json!({"check_id": "xy", "submitter": agora_types::Address([3;20]).to_bech32()}),
        });
        assert_eq!(bad_cash.error.as_ref().unwrap().code, -32602);
    }

    #[test]
    fn get_drc_payment_channel_query_malformed_and_unknown() {
        let backend = InMemoryBackend::new();
        let mut rpc = RpcDispatcher::new(backend);
        let bad = rpc.handle(RpcRequest {
            id: Some(json!(103)),
            method: "agora_getDrcPaymentChannel".into(),
            params: json!({"channel_id": "not-hex"}),
        });
        assert_eq!(bad.error.as_ref().unwrap().code, -32602);
        let zero = rpc.handle(RpcRequest {
            id: Some(json!(104)),
            method: "agora_getDrcPaymentChannel".into(),
            params: json!({"channel_id": Hash::ZERO.to_hex()}),
        });
        assert_eq!(zero.error.as_ref().unwrap().code, -32602);
    }

    #[test]
    fn submit_and_query_tlt_covenant() {
        let tx = agora_types::TltCovenantTx {
            version: agora_types::TLT_COVENANT_TX_VERSION,
            inputs: vec![agora_types::TltCovenantInput {
                previous_outpoint: agora_types::OutPoint {
                    tx_id: Hash([4; 32]),
                    index: 0,
                },
                sequence: agora_types::TLT_SEQUENCE_FINAL - 1,
                script_sig: vec![9],
            }],
            outputs: vec![agora_types::TltCovenantOutput {
                value: Amount::from_base_units(1),
                script_pubkey: vec![0x76],
            }],
            lock_time: 0,
            nonce: 4,
        };
        let mut rpc = RpcDispatcher::new(InMemoryBackend::new());
        let submitted = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_submitTltCovenant".into(),
            params: json!({ "covenant": tx }),
        });
        assert!(submitted.error.is_none(), "{submitted:?}");
        let body = submitted.result.unwrap();
        assert_eq!(body["tx_id"], tx.tx_id().to_hex());
        let queried = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getTltCovenant".into(),
            params: json!({ "tx_id": tx.tx_id().to_hex() }),
        });
        let found = queried.result.unwrap();
        assert_eq!(found["status"], "pending");
        assert_eq!(found["tx_id"], tx.tx_id().to_hex());
        assert!(RpcMethod::parse("agora_submitTltCovenant").is_some());
    }

    #[test]
    fn submit_and_query_data_commitment() {
        use agora_types::DataAvailabilityCommitment;

        let authorization = DataCommitmentAuthorization::unsigned(
            Address([7; 20]),
            0,
            DataAvailabilityCommitment::agora_layers_ovolos_batch(
                "agora-ovolos-testnet-1".into(),
                Hash([1; 32]),
                Hash([2; 32]),
                3,
                Hash([4; 32]),
                Hash([5; 32]),
                Hash([6; 32]),
                7,
                8,
            ),
        );
        let mut signed = authorization.clone();
        signed.public_key = vec![1; 33];
        signed.signature = vec![2; 64];
        let mut rpc = RpcDispatcher::new(InMemoryBackend::new());
        let submitted = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_submitDataCommitment".into(),
            params: json!({ "authorization": signed }),
        });
        assert!(submitted.error.is_none(), "{submitted:?}");
        let id = submitted.result.unwrap()["authorization_id"]
            .as_str()
            .unwrap()
            .to_string();
        let queried = rpc.handle(RpcRequest {
            id: Some(json!(2)),
            method: "agora_getDataCommitment".into(),
            params: json!({ "authorization_id": id }),
        });
        let found = queried.result.unwrap();
        assert_eq!(found["status"], "pending");
        assert_eq!(found["lab_record_da"], false);
        assert_eq!(found["finalized"], false);
        assert!(RpcMethod::parse("agora_submitDataCommitment").is_some());
        assert!(RpcMethod::parse("agora_getDataCommitment").is_some());
    }

    #[test]
    fn book_offers_accept_human_readable_sides() {
        let issuer = Address::from_hex("aabbccddeeff00112233445566778899aabbccdd").unwrap();
        let mut rpc = RpcDispatcher::new(InMemoryBackend::new());
        let page = rpc.handle(RpcRequest {
            id: Some(json!(1)),
            method: "agora_getDrcBookOffers".into(),
            params: json!({
                "pays": { "type": "native_drc" },
                "gets": {
                    "type": "issued",
                    "issuer": issuer.to_bech32_hrp("agoratest"),
                    "currency": "USD"
                },
                "limit": 8
            }),
        });
        assert!(page.error.is_none(), "{page:?}");
        assert_eq!(page.result.unwrap()["offers"], json!([]));
    }
}

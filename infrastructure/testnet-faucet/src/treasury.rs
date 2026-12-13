//! Non-mint faucet funding: signed spends from a treasury UTXO set.
//!
//! Replaces `agora_fundAddress` mints for public testnet. The treasury key is
//! either:
//! - BIP-44 external(0) from `AGORA_FAUCET_MNEMONIC` (frozen v2 premine uses
//!   the well-known `abandon … about` phrase), or
//! - a raw secp256k1 secret via `AGORA_FAUCET_SECRET_HEX` (Trident ceremony
//!   TLT allocation; load from `ceremony-testnet.operator-secrets.json`).

use agora_crypto::{derive_bip44, seed_from_mnemonic, sign_transaction_bound, Bip44Path, KeyPair};
use agora_types::{Address, Amount, Hash, OutPoint, Transaction, TxIn, TxOut};
use serde_json::json;

use crate::node_rpc;

/// Default relay fee charged on each treasury drip (base units).
pub const TREASURY_DRIP_FEE: u64 = 1;

#[derive(Debug, Clone)]
struct RpcUtxo {
    tx_id: Hash,
    index: u32,
    value: u64,
}

/// Build, sign, and submit a treasury → recipient transfer; return recipient balance.
pub async fn drip_from_treasury(
    rpc_url: &str,
    mnemonic: &str,
    recipient: Address,
    amount: Amount,
) -> Result<Amount, String> {
    let seed = seed_from_mnemonic(mnemonic, "").map_err(|e| e.to_string())?;
    let kp = derive_bip44(&seed, &Bip44Path::external(0)).map_err(|e| e.to_string())?;
    let change_kp = derive_bip44(&seed, &Bip44Path::new(0, 1, 0)).map_err(|e| e.to_string())?;
    drip_signed(rpc_url, &kp, change_kp.address(), recipient, amount).await
}

/// Same as [`drip_from_treasury`] but signs with a raw 32-byte secp256k1 secret
/// (64 lowercase hex chars). Change returns to the same treasury address so the
/// ceremony TLT allocation stays spendable without a BIP-44 mnemonic.
pub async fn drip_from_secret_hex(
    rpc_url: &str,
    secret_hex: &str,
    recipient: Address,
    amount: Amount,
) -> Result<Amount, String> {
    let secret = parse_secret_hex(secret_hex)?;
    let kp = KeyPair::from_secret_bytes(&secret).map_err(|e| e.to_string())?;
    let change = kp.address();
    drip_signed(rpc_url, &kp, change, recipient, amount).await
}

fn parse_secret_hex(secret_hex: &str) -> Result<[u8; 32], String> {
    let hex = secret_hex.trim();
    if hex.len() != 64 {
        return Err(format!(
            "AGORA_FAUCET_SECRET_HEX must be 64 hex chars, got {}",
            hex.len()
        ));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|e| format!("bad secret hex: {e}"))?;
    }
    Ok(out)
}

async fn drip_signed(
    rpc_url: &str,
    kp: &KeyPair,
    change_address: Address,
    recipient: Address,
    amount: Amount,
) -> Result<Amount, String> {
    let treasury = kp.address();

    let utxos = get_utxos(rpc_url, &treasury).await?;
    let need = amount
        .as_base_units()
        .checked_add(TREASURY_DRIP_FEE)
        .ok_or_else(|| "drip amount overflow".to_string())?;

    let mut selected = Vec::new();
    let mut total_in = 0u64;
    let mut sorted = utxos;
    sorted.sort_by_key(|utxo| std::cmp::Reverse(utxo.value));
    for u in sorted {
        total_in = total_in.saturating_add(u.value);
        selected.push(u);
        if total_in >= need {
            break;
        }
    }
    if total_in < need {
        return Err(format!(
            "treasury insufficient: have {total_in}, need {need}"
        ));
    }

    let change = total_in - need;
    let mut outputs = vec![TxOut {
        value: amount,
        address: recipient,
    }];
    if change > 0 {
        outputs.push(TxOut {
            value: Amount::from_base_units(change),
            address: change_address,
        });
    }

    let inputs: Vec<TxIn> = selected
        .iter()
        .map(|u| TxIn {
            previous_outpoint: OutPoint {
                tx_id: u.tx_id,
                index: u.index,
            },
        })
        .collect();

    let (chain_id, genesis) = node_signing_identity(rpc_url).await?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1);
    let mut tx = Transaction::unsigned(1, inputs, outputs, nonce);
    sign_transaction_bound(&mut tx, kp, &chain_id, &genesis).map_err(|e| e.to_string())?;

    submit_transaction(rpc_url, &tx).await?;
    node_rpc::get_balance(rpc_url, &recipient).await
}

async fn node_signing_identity(rpc_url: &str) -> Result<(String, Hash), String> {
    let resp = node_rpc::rpc_call(rpc_url, "agora_getNodeInfo", json!([])).await?;
    let value = resp
        .result
        .ok_or_else(|| format!("getNodeInfo error: {:?}", resp.error))?;
    let chain_id = value
        .get("chain_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| {
            value.get("network").and_then(|v| v.as_str()).map(|net| {
                match net.to_ascii_lowercase().as_str() {
                    "mainnet" => "agora-mainnet-1".into(),
                    "testnet" => "agora-testnet-1".into(),
                    _ => "agora-dev".into(),
                }
            })
        })
        .ok_or_else(|| "getNodeInfo missing chain_id/network".to_string())?;
    let genesis_hex = value
        .get("genesis_hash")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "getNodeInfo missing genesis_hash".to_string())?;
    let genesis =
        Hash::from_hex(genesis_hex).ok_or_else(|| format!("bad genesis_hash {genesis_hex}"))?;
    Ok((chain_id, genesis))
}

async fn get_utxos(rpc_url: &str, address: &Address) -> Result<Vec<RpcUtxo>, String> {
    let resp = node_rpc::rpc_call(
        rpc_url,
        "agora_getUtxos",
        json!({ "address": address.to_hex() }),
    )
    .await?;
    let value = resp
        .result
        .ok_or_else(|| format!("getUtxos error: {:?}", resp.error))?;
    let list = value
        .get("utxos")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("missing utxos in {value}"))?;
    let mut out = Vec::with_capacity(list.len());
    for u in list {
        let tx_hex = u
            .get("tx_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "utxo missing tx_id".to_string())?;
        let tx_id = Hash::from_hex(tx_hex).ok_or_else(|| format!("bad tx_id {tx_hex}"))?;
        let index = u
            .get("index")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "utxo missing index".to_string())? as u32;
        let value = u
            .get("value")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "utxo missing value".to_string())?;
        out.push(RpcUtxo {
            tx_id,
            index,
            value,
        });
    }
    Ok(out)
}

async fn submit_transaction(rpc_url: &str, tx: &Transaction) -> Result<Hash, String> {
    let resp = node_rpc::rpc_call(
        rpc_url,
        "agora_submitTransaction",
        serde_json::to_value(tx).map_err(|e| e.to_string())?,
    )
    .await?;
    let value = resp
        .result
        .ok_or_else(|| format!("submit error: {:?}", resp.error))?;
    let id = value
        .get("tx_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing tx_id in {value}"))?;
    Hash::from_hex(id).ok_or_else(|| format!("bad tx_id {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn treasury_address_matches_abandon_external0() {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let seed = seed_from_mnemonic(phrase, "").unwrap();
        let kp = derive_bip44(&seed, &Bip44Path::external(0)).unwrap();
        // Stable vector used by testnet premine / smoke-tx.
        assert_eq!(
            kp.address().to_hex(),
            "ff9ec96f09eb154d038a552ecae59c50204ea9a9"
        );
    }

    #[test]
    fn ceremony_tlt_secret_parses_and_matches_allocation_address() {
        // Ceremony-owned TLT secret from docs/genesis/ceremony-testnet.operator-secrets.json
        // (not retired M2 lab fill 0xb3).
        let secret = "e5baeb128533a6d5ec78a68ccfeb0eab193f763e40e3415a09e37429e9869658";
        let bytes = parse_secret_hex(secret).unwrap();
        let kp = KeyPair::from_secret_bytes(&bytes).unwrap();
        assert_eq!(
            kp.address().to_bech32_hrp("agoratest"),
            "agoratest19vjhx2cxkdt8305y0l28vuaa99gv2sfgaxsafd"
        );
    }
}

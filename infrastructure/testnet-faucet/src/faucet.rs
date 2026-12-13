use std::collections::HashMap;
use std::time::{Duration, Instant};

use agora_rpc::{InMemoryBackend, RpcBackend};
use agora_types::{Address, Amount};

use crate::error::{FaucetError, Result};
use crate::node_rpc;
use crate::treasury;

/// Well-known BIP-39 phrase matching the frozen testnet premine / smoke-tx wallet.
pub const TESTNET_TREASURY_MNEMONIC: &str =
    "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

/// Faucet drip policy.
#[derive(Debug, Clone)]
pub struct FaucetConfig {
    /// Base units credited per successful drip.
    pub drip_amount: Amount,
    /// Minimum time between drips for the same address.
    pub cooldown: Duration,
    /// Optional hard cap on total faucet spend (None = unlimited).
    pub max_total: Option<Amount>,
}

impl Default for FaucetConfig {
    fn default() -> Self {
        Self {
            drip_amount: Amount::from_whole(10).expect("10 AGORA"),
            cooldown: Duration::from_secs(60),
            max_total: None,
        }
    }
}

/// Treasury signing material for non-mint drips.
#[derive(Debug, Clone)]
pub enum TreasurySigner {
    /// BIP-44 external(0) from a BIP-39 mnemonic (frozen v2 premine path).
    Mnemonic(String),
    /// Raw 32-byte secp256k1 secret as 64 hex chars (Trident ceremony TLT).
    SecretHex(String),
}

/// Where drip credits are applied.
#[derive(Debug)]
pub enum FundingTarget {
    /// Unit-test / offline ledger (not spendable on a live node).
    Memory(Box<InMemoryBackend>),
    /// Live `agora-node` via `agora_fundAddress` (lab mint — not for public testnet).
    Node { rpc_url: String },
    /// Live node via signed spends from a treasury UTXO (public-testnet path).
    Treasury {
        rpc_url: String,
        signer: TreasurySigner,
    },
}

/// Rate-limited faucet that credits memory, mints, or treasury spends.
#[derive(Debug)]
pub struct FaucetService {
    config: FaucetConfig,
    target: FundingTarget,
    last_drip: HashMap<Address, Instant>,
    total_dispensed: Amount,
}

impl FaucetService {
    pub fn memory(config: FaucetConfig) -> Self {
        Self {
            config,
            target: FundingTarget::Memory(Box::new(InMemoryBackend::new())),
            last_drip: HashMap::new(),
            total_dispensed: Amount::ZERO,
        }
    }

    pub fn node(config: FaucetConfig, rpc_url: impl Into<String>) -> Self {
        Self {
            config,
            target: FundingTarget::Node {
                rpc_url: rpc_url.into(),
            },
            last_drip: HashMap::new(),
            total_dispensed: Amount::ZERO,
        }
    }

    /// Public-testnet constructor: signed spends from BIP-44 external(0).
    pub fn treasury(
        config: FaucetConfig,
        rpc_url: impl Into<String>,
        mnemonic: impl Into<String>,
    ) -> Self {
        Self::treasury_signer(config, rpc_url, TreasurySigner::Mnemonic(mnemonic.into()))
    }

    /// Public Trident constructor: signed spends from a raw ceremony secret.
    pub fn treasury_secret_hex(
        config: FaucetConfig,
        rpc_url: impl Into<String>,
        secret_hex: impl Into<String>,
    ) -> Self {
        Self::treasury_signer(
            config,
            rpc_url,
            TreasurySigner::SecretHex(secret_hex.into()),
        )
    }

    pub fn treasury_signer(
        config: FaucetConfig,
        rpc_url: impl Into<String>,
        signer: TreasurySigner,
    ) -> Self {
        Self {
            config,
            target: FundingTarget::Treasury {
                rpc_url: rpc_url.into(),
                signer,
            },
            last_drip: HashMap::new(),
            total_dispensed: Amount::ZERO,
        }
    }

    /// Backward-compatible constructor (in-memory ledger).
    pub fn new(config: FaucetConfig) -> Self {
        Self::memory(config)
    }

    pub fn with_backend(config: FaucetConfig, backend: InMemoryBackend) -> Self {
        Self {
            config,
            target: FundingTarget::Memory(Box::new(backend)),
            last_drip: HashMap::new(),
            total_dispensed: Amount::ZERO,
        }
    }

    pub fn is_treasury(&self) -> bool {
        matches!(self.target, FundingTarget::Treasury { .. })
    }

    pub async fn balance(&self, address: &Address) -> Result<Amount> {
        match &self.target {
            FundingTarget::Memory(backend) => Ok(backend.get_balance(address)),
            FundingTarget::Node { rpc_url } | FundingTarget::Treasury { rpc_url, .. } => {
                node_rpc::get_balance(rpc_url, address)
                    .await
                    .map_err(FaucetError::Backend)
            }
        }
    }

    pub async fn drip(&mut self, address: Address) -> Result<Amount> {
        if let Some(last) = self.last_drip.get(&address) {
            let elapsed = last.elapsed();
            if elapsed < self.config.cooldown {
                let remain = (self.config.cooldown - elapsed).as_secs().max(1);
                return Err(FaucetError::RateLimited(remain));
            }
        }

        if let Some(max) = self.config.max_total {
            let next = self
                .total_dispensed
                .checked_add(self.config.drip_amount)
                .ok_or(FaucetError::Exhausted)?;
            if next > max {
                return Err(FaucetError::Exhausted);
            }
        }

        let new_balance = match &mut self.target {
            FundingTarget::Memory(backend) => backend
                .fund_address(address, self.config.drip_amount)
                .map_err(|e| FaucetError::Backend(e.to_string()))?,
            FundingTarget::Node { rpc_url } => {
                node_rpc::fund_address(rpc_url, address, self.config.drip_amount)
                    .await
                    .map_err(FaucetError::Backend)?
            }
            FundingTarget::Treasury { rpc_url, signer } => match signer {
                TreasurySigner::Mnemonic(mnemonic) => treasury::drip_from_treasury(
                    rpc_url,
                    mnemonic,
                    address,
                    self.config.drip_amount,
                )
                .await
                .map_err(FaucetError::Backend)?,
                TreasurySigner::SecretHex(secret_hex) => treasury::drip_from_secret_hex(
                    rpc_url,
                    secret_hex,
                    address,
                    self.config.drip_amount,
                )
                .await
                .map_err(FaucetError::Backend)?,
            },
        };

        self.last_drip.insert(address, Instant::now());
        self.total_dispensed = self
            .total_dispensed
            .checked_add(self.config.drip_amount)
            .unwrap_or(self.total_dispensed);
        Ok(new_balance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drip_and_rate_limit() {
        let mut faucet = FaucetService::memory(FaucetConfig {
            drip_amount: Amount::from_base_units(1_000),
            cooldown: Duration::from_secs(3600),
            max_total: Some(Amount::from_base_units(2_000)),
        });
        let addr = Address::from_hex("0102030405060708090a0b0c0d0e0f1011121314").unwrap();
        assert_eq!(faucet.drip(addr).await.unwrap().as_base_units(), 1_000);
        assert!(matches!(
            faucet.drip(addr).await,
            Err(FaucetError::RateLimited(_))
        ));
    }

    #[test]
    fn treasury_constructor_flags_mode() {
        let f = FaucetService::treasury(
            FaucetConfig::default(),
            "http://127.0.0.1:8545/rpc",
            TESTNET_TREASURY_MNEMONIC,
        );
        assert!(f.is_treasury());
        let s = FaucetService::treasury_secret_hex(
            FaucetConfig::default(),
            "http://127.0.0.1:8545/rpc",
            "e5baeb128533a6d5ec78a68ccfeb0eab193f763e40e3415a09e37429e9869658",
        );
        assert!(s.is_treasury());
    }
}

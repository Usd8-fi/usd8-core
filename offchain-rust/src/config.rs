use crate::Address;
use serde::Serialize;
use sha3::{Digest, Keccak256};
use std::collections::BTreeMap;
use thiserror::Error;

/// Settlement rule-set version, committed into every artifact's `configHash`.
/// Bump it whenever settlement output for the same chain state can change; see
/// `CONFIG_VERSIONS.md`. `tests/engine.rs` pins golden outputs to this value.
///
/// 5.1.0: cover pools whose asset is the insured token are excluded from the
/// incident budget (zero balance, kept in the arrays for snapshot parity).
/// 5.2.0: every settlement USD price is the median of oracle readings over the
/// Registry's incident-open TWAP window ending at the claim deadline, not one
/// reading at the claim-deadline block. Unavailable readings are skipped if two
/// thirds of the window is usable; excluded pools are no longer priced.
/// 5.3.0: the holding check uses end-of-block balances. The commitment also changes because
/// history is read in wider ranges and `logResultCap` no longer exists.
pub const CONFIG_VERSION: &str = "5.3.0";
/// Widest `eth_getLogs` request. Refused ranges are split, so this only sets the first try.
pub const MAX_LOG_RANGE: u64 = 100_000;
/// Range used to repeat a read whose result did not match chain state.
pub const RESCAN_LOG_RANGE: u64 = 1_000;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("registry address is zero")]
    ZeroRegistry,
    #[error("defiInsurance address is zero")]
    ZeroDefiInsurance,
    #[error("chain {0} is not in the supported network table")]
    UnsupportedChain(u64),
    #[error("booster boostBps must be a nonzero uint16: {0}")]
    InvalidBoosterBoostBps(u64),
    #[error("maxOracleStaleness must be positive")]
    InvalidOracleStaleness,
    #[error("no on-chain USD feed configured for pool asset {0}")]
    MissingAssetFeed(Address),
    #[error("derived configuration JSON failed: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct BootstrapConfig {
    pub version: &'static str,
    pub chain_id: u64,
    pub registry: Address,
    pub defi_insurance: Address,
    pub booster_id: u64,
    pub booster_boost_bps: u64,
    pub asset_usd_feed: BTreeMap<Address, Address>,
    pub max_oracle_staleness: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Commitment<'a> {
    version: &'a str,
    chain_id: String,
    registry: String,
    defi_insurance: String,
    booster_id: String,
    booster_boost_bps: String,
    asset_usd_feed: Vec<(String, String)>,
    max_oracle_staleness: String,
    max_log_range: String,
}

impl BootstrapConfig {
    pub fn derived(
        chain_id: u64,
        registry: Address,
        defi_insurance: Address,
        booster_id: u64,
        booster_boost_bps: u64,
        asset_usd_feed: BTreeMap<Address, Address>,
        max_oracle_staleness: u64,
    ) -> Result<Self, ConfigError> {
        if crate::network::network_for_chain(chain_id).is_none() {
            return Err(ConfigError::UnsupportedChain(chain_id));
        }
        if registry.is_zero() {
            return Err(ConfigError::ZeroRegistry);
        }
        if defi_insurance.is_zero() {
            return Err(ConfigError::ZeroDefiInsurance);
        }
        if booster_boost_bps == 0 || booster_boost_bps > u64::from(u16::MAX) {
            return Err(ConfigError::InvalidBoosterBoostBps(booster_boost_bps));
        }
        if max_oracle_staleness == 0 {
            return Err(ConfigError::InvalidOracleStaleness);
        }
        if let Some(asset) = asset_usd_feed
            .iter()
            .find_map(|(asset, feed)| feed.is_zero().then_some(*asset))
        {
            return Err(ConfigError::MissingAssetFeed(asset));
        }
        Ok(Self {
            version: CONFIG_VERSION,
            chain_id,
            registry,
            defi_insurance,
            booster_id,
            booster_boost_bps,
            asset_usd_feed,
            max_oracle_staleness,
        })
    }

    fn commitment(&self) -> Commitment<'_> {
        Commitment {
            version: self.version,
            chain_id: self.chain_id.to_string(),
            registry: self.registry.to_string(),
            defi_insurance: self.defi_insurance.to_string(),
            booster_id: self.booster_id.to_string(),
            booster_boost_bps: self.booster_boost_bps.to_string(),
            asset_usd_feed: self
                .asset_usd_feed
                .iter()
                .map(|(asset, feed)| (asset.to_string(), feed.to_string()))
                .collect(),
            max_oracle_staleness: self.max_oracle_staleness.to_string(),
            max_log_range: MAX_LOG_RANGE.to_string(),
        }
    }

    pub fn commitment_json(&self) -> Result<String, ConfigError> {
        Ok(serde_json::to_string(&self.commitment())?)
    }

    pub fn hash(&self) -> Result<String, ConfigError> {
        let mut hasher = Keccak256::new();
        hasher.update(self.commitment_json()?.as_bytes());
        Ok(format!("0x{}", hex::encode(hasher.finalize())))
    }

    pub fn asset_feed(&self, asset: Address) -> Result<Address, ConfigError> {
        self.asset_usd_feed
            .get(&asset)
            .copied()
            .ok_or(ConfigError::MissingAssetFeed(asset))
    }
}

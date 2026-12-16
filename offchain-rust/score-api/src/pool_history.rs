//! Daily cover-pool reward history for the public site's APY figures.
//!
//! The site computes each pool's trailing APY from the pool's state at the start of the
//! window plus every event that changed staked assets or the reward stream afterwards.
//! Public browser RPCs no longer serve that much history, so this module reads it once per
//! UTC day on the server (free RPC first, paid fallback after) and the site replays it with
//! its existing math. Display only: nothing here feeds claims or settlement.

use alloy_primitives::{Address as AlloyAddress, B256, U256};
use alloy_sol_types::{SolEvent, sol};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use thiserror::Error;
use usd8_settlement::Address;
use usd8_settlement::abi::IRegistry;
use usd8_settlement::chain::{
    BlockAnchor, ChainError, assert_contract_code_at, block_by_number, contract_call,
};
use usd8_settlement::config::LOG_RESULT_CAP;
use usd8_settlement::rpc::{LogFilter, LogRange, Rpc, RpcError, RpcLog, get_logs};

/// Bump when the response shape changes so stale cached rows are recomputed.
pub const POOL_HISTORY_VERSION: u32 = 1;
/// Matches the site's trailing window (`TRAILING_WINDOW_SECONDS` / `BLOCK_SECONDS`).
pub const TRAILING_WINDOW_SECONDS: u64 = 30 * 24 * 60 * 60;
const BLOCK_SECONDS: u64 = 12;
const MAX_POOLS: usize = 32;
const MAX_EVENTS_PER_POOL: usize = 5_000;
const PARALLEL_BLOCK_READS: usize = 4;

sol! {
    interface ICoverPoolHistory {
        event Deposit(address indexed sender, address indexed owner, uint256 assets, uint256 shares);
        event RedeemRequested(address indexed user, uint256 shares);
        event ExitEpochSettled(uint64 indexed exitEpoch, uint256 shares, uint256 assets);
        event ClaimPaid(address indexed to, uint256 amount);
        event RewardNotified(uint256 amount, uint128 newRate, uint64 newPeriodFinish);

        function totalAssets() external view returns (uint256);
        function totalSupply() external view returns (uint256);
        function balanceOf(address account) external view returns (uint256);
        function rewardRate() external view returns (uint128);
        function periodFinish() external view returns (uint64);
    }
}

#[derive(Debug, Error)]
pub enum PoolHistoryError {
    #[error(transparent)]
    Chain(#[from] ChainError),
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error("invalid pool history: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PoolEvent {
    pub block_number: String,
    pub timestamp: String,
    pub log_index: u64,
    /// `deposit`, `escrow`, `exit`, `claim` or `reward`, as the site's replay expects.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_finish: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PoolHistory {
    pub address: String,
    pub start_block: String,
    pub start_timestamp: String,
    pub total_assets: String,
    pub total_supply: String,
    /// Shares held by the pool itself (queued exits) at the window start.
    pub escrow_shares: String,
    pub reward_rate: String,
    pub period_finish: String,
    pub events: Vec<PoolEvent>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PoolHistorySnapshot {
    pub version: u32,
    pub chain_id: String,
    pub registry: String,
    /// UTC day (seconds) this snapshot belongs to.
    pub epoch: String,
    pub reference_block: String,
    pub reference_timestamp: String,
    pub window_seconds: String,
    pub pools: Vec<PoolHistory>,
    pub log_requests: String,
    pub cache_status: String,
}

fn alloy(address: Address) -> AlloyAddress {
    AlloyAddress::from(address.into_bytes())
}

fn settlement(address: AlloyAddress) -> Address {
    Address::from_bytes(address.into_array())
}

fn topic(hash: B256) -> Value {
    Value::String(format!("{hash:#x}"))
}

fn decode<E: SolEvent>(log: &RpcLog) -> Result<E, PoolHistoryError> {
    let topics = log
        .topics
        .iter()
        .map(|topic| B256::from_str(topic))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| PoolHistoryError::Invalid(format!("topic: {error}")))?;
    let data = hex::decode(log.data.trim_start_matches("0x"))
        .map_err(|error| PoolHistoryError::Invalid(format!("data: {error}")))?;
    E::decode_raw_log_validate(topics, &data).map_err(|error| {
        PoolHistoryError::Invalid(format!(
            "{} at {}:{}: {error}",
            E::SIGNATURE,
            log.block_number,
            log.log_index
        ))
    })
}

fn amount(value: U256) -> Option<String> {
    Some(value.to_string())
}

/// One replay event without its timestamp (filled in from the block later).
fn event_of(log: &RpcLog) -> Result<PoolEvent, PoolHistoryError> {
    let topic0 = log
        .topics
        .first()
        .and_then(|topic| B256::from_str(topic).ok())
        .ok_or_else(|| PoolHistoryError::Invalid("log without topic".to_owned()))?;
    let mut event = PoolEvent {
        block_number: log.block_number.to_string(),
        timestamp: String::new(),
        log_index: log.log_index,
        kind: String::new(),
        assets: None,
        shares: None,
        rate: None,
        period_finish: None,
    };
    if topic0 == ICoverPoolHistory::Deposit::SIGNATURE_HASH {
        let decoded = decode::<ICoverPoolHistory::Deposit>(log)?;
        event.kind = "deposit".to_owned();
        event.assets = amount(decoded.assets);
        event.shares = amount(decoded.shares);
    } else if topic0 == ICoverPoolHistory::RedeemRequested::SIGNATURE_HASH {
        let decoded = decode::<ICoverPoolHistory::RedeemRequested>(log)?;
        event.kind = "escrow".to_owned();
        event.shares = amount(decoded.shares);
    } else if topic0 == ICoverPoolHistory::ExitEpochSettled::SIGNATURE_HASH {
        let decoded = decode::<ICoverPoolHistory::ExitEpochSettled>(log)?;
        event.kind = "exit".to_owned();
        event.assets = amount(decoded.assets);
        event.shares = amount(decoded.shares);
    } else if topic0 == ICoverPoolHistory::ClaimPaid::SIGNATURE_HASH {
        let decoded = decode::<ICoverPoolHistory::ClaimPaid>(log)?;
        event.kind = "claim".to_owned();
        event.assets = amount(decoded.amount);
    } else if topic0 == ICoverPoolHistory::RewardNotified::SIGNATURE_HASH {
        let decoded = decode::<ICoverPoolHistory::RewardNotified>(log)?;
        event.kind = "reward".to_owned();
        event.rate = Some(decoded.newRate.to_string());
        event.period_finish = Some(decoded.newPeriodFinish.to_string());
    } else {
        return Err(PoolHistoryError::Invalid(format!(
            "unexpected event {topic0:#x}"
        )));
    }
    Ok(event)
}

pub fn pool_event_filter(pool: Address) -> LogFilter {
    LogFilter {
        address: pool.to_string(),
        topics: vec![Value::Array(vec![
            topic(ICoverPoolHistory::Deposit::SIGNATURE_HASH),
            topic(ICoverPoolHistory::RedeemRequested::SIGNATURE_HASH),
            topic(ICoverPoolHistory::ExitEpochSettled::SIGNATURE_HASH),
            topic(ICoverPoolHistory::ClaimPaid::SIGNATURE_HASH),
            topic(ICoverPoolHistory::RewardNotified::SIGNATURE_HASH),
        ])],
    }
}

async fn has_code<R: Rpc + ?Sized>(
    rpc: &R,
    pool: Address,
    block: u64,
) -> Result<bool, PoolHistoryError> {
    match assert_contract_code_at(rpc, &pool.to_string(), "cover pool", block).await {
        Ok(()) => Ok(true),
        Err(ChainError::MissingCode { .. }) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The window start: 30 days of blocks before the reference, or the pool's first block
/// with code if it is younger (the site uses the configured deploy block the same way).
async fn window_start<R: Rpc + ?Sized>(
    rpc: &R,
    pool: Address,
    reference: u64,
) -> Result<u64, PoolHistoryError> {
    let earliest = reference.saturating_sub(TRAILING_WINDOW_SECONDS / BLOCK_SECONDS);
    if has_code(rpc, pool, earliest).await? {
        return Ok(earliest);
    }
    let (mut low, mut high) = (earliest, reference);
    if !has_code(rpc, pool, high).await? {
        return Err(PoolHistoryError::Invalid(format!(
            "pool {pool} has no code at reference block {reference}"
        )));
    }
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        if has_code(rpc, pool, middle).await? {
            high = middle;
        } else {
            low = middle;
        }
    }
    Ok(high)
}

async fn pool_history_at<R: Rpc + ?Sized>(
    rpc: &R,
    pool: Address,
    reference: &BlockAnchor,
) -> Result<(PoolHistory, u64), PoolHistoryError> {
    let start_block = window_start(rpc, pool, reference.number).await?;
    let at = Some(start_block);
    let escrow_call = ICoverPoolHistory::balanceOfCall {
        account: alloy(pool),
    };
    let (start, assets, supply, escrow, rate, finish) = tokio::try_join!(
        block_by_number(rpc, start_block),
        contract_call(rpc, pool, &ICoverPoolHistory::totalAssetsCall {}, at),
        contract_call(rpc, pool, &ICoverPoolHistory::totalSupplyCall {}, at),
        contract_call(rpc, pool, &escrow_call, at),
        contract_call(rpc, pool, &ICoverPoolHistory::rewardRateCall {}, at),
        contract_call(rpc, pool, &ICoverPoolHistory::periodFinishCall {}, at),
    )?;
    let (logs, metrics) = get_logs(
        rpc,
        &pool_event_filter(pool),
        start_block + 1,
        reference.number,
        LogRange::Adaptive,
        LOG_RESULT_CAP,
    )
    .await?;
    if logs.len() > MAX_EVENTS_PER_POOL {
        return Err(PoolHistoryError::Invalid(format!(
            "pool {pool} has more than {MAX_EVENTS_PER_POOL} events in the window"
        )));
    }
    let mut events = logs.iter().map(event_of).collect::<Result<Vec<_>, _>>()?;
    let blocks = logs
        .iter()
        .map(|log| log.block_number)
        .collect::<BTreeSet<_>>();
    let timestamps = stream::iter(blocks)
        .map(|number| async move {
            block_by_number(rpc, number)
                .await
                .map(|block| (number, block.timestamp))
        })
        .buffered(PARALLEL_BLOCK_READS)
        .try_collect::<BTreeMap<_, _>>()
        .await?;
    for event in &mut events {
        let number = event.block_number.parse::<u64>().unwrap_or_default();
        event.timestamp = timestamps
            .get(&number)
            .ok_or_else(|| PoolHistoryError::Invalid(format!("missing block {number}")))?
            .to_string();
    }
    events.sort_by_key(|event| {
        (
            event.block_number.parse::<u64>().unwrap_or_default(),
            event.log_index,
        )
    });
    Ok((
        PoolHistory {
            address: pool.to_string(),
            start_block: start_block.to_string(),
            start_timestamp: start.timestamp.to_string(),
            total_assets: assets.to_string(),
            total_supply: supply.to_string(),
            escrow_shares: escrow.to_string(),
            reward_rate: rate.to_string(),
            period_finish: finish.to_string(),
            events,
        },
        metrics.requests,
    ))
}

/// Reward history of every Registry cover pool for the 30 days ending at `reference`.
pub async fn pool_histories_at<R: Rpc + ?Sized>(
    rpc: &R,
    chain_id: u64,
    registry: Address,
    reference: &BlockAnchor,
    epoch: u64,
) -> Result<PoolHistorySnapshot, PoolHistoryError> {
    let topology = contract_call(
        rpc,
        registry,
        &IRegistry::coverPoolsCall {},
        Some(reference.number),
    )
    .await?;
    if topology.poolAddrs.len() > MAX_POOLS {
        return Err(PoolHistoryError::Invalid("too many cover pools".to_owned()));
    }
    let mut pools = Vec::with_capacity(topology.poolAddrs.len());
    let mut log_requests = 0u64;
    for pool in topology.poolAddrs.into_iter().map(settlement) {
        let (history, requests) = pool_history_at(rpc, pool, reference).await?;
        log_requests += requests;
        pools.push(history);
    }
    Ok(PoolHistorySnapshot {
        version: POOL_HISTORY_VERSION,
        chain_id: chain_id.to_string(),
        registry: registry.to_string(),
        epoch: epoch.to_string(),
        reference_block: reference.number.to_string(),
        reference_timestamp: reference.timestamp.to_string(),
        window_seconds: TRAILING_WINDOW_SECONDS.to_string(),
        pools,
        log_requests: log_requests.to_string(),
        cache_status: "computed".to_owned(),
    })
}

use crate::abi::{
    IAggregatorV3, IDefiInsurance, IERC20, IERC1155, IMulticall3, IRegistry, ISingleAssetCoverPool,
};
use crate::config::{BootstrapConfig, RESCAN_LOG_RANGE};
use crate::engine::is_circular_pool;
use crate::incident_open::MAX_INCIDENT_OPEN_SAMPLES;
use crate::rpc::{
    LogFilter, LogMetrics, LogPart, MAX_BATCH_BYTES, MAX_BATCH_METHODS, MAX_CONCURRENT_REQUESTS,
    Rpc, RpcError, RpcLog, get_logs, read_logs,
};
use crate::{Address, ClaimEvent, EventKind};
use alloy_primitives::{Address as AlloyAddress, B256, Bytes, U256, address};
use alloy_sol_types::{SolCall, SolEvent};
use futures_util::stream::{self, StreamExt, TryStreamExt};
use num_bigint::{BigInt, BigUint};
use num_traits::ToPrimitive;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::str::FromStr;
use thiserror::Error;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockAnchor {
    pub number: u64,
    pub timestamp: u64,
    pub hash: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettlementAnchors {
    pub reference: BlockAnchor,
    pub open: BlockAnchor,
    pub window_end: BlockAnchor,
    pub finalized_head: BlockAnchor,
}

#[derive(Debug, Error)]
pub enum ChainError {
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error("invalid RPC quantity for {0}")]
    InvalidQuantity(&'static str),
    #[error("invalid block response: {0}")]
    InvalidBlock(String),
    #[error(
        "claim window is not finalized: deadline {deadline}, finalized head {head} timestamp {timestamp}"
    )]
    WindowNotFinalized {
        deadline: u64,
        head: u64,
        timestamp: u64,
    },
    #[error(
        "settlement anchor is not finalized: reference {reference}, open {open}, finalized head {head}"
    )]
    AnchorNotFinalized {
        reference: u64,
        open: u64,
        head: u64,
    },
    #[error("anchor hash changed for {name} block {block}: {before} -> {after}")]
    AnchorChanged {
        name: &'static str,
        block: u64,
        before: String,
        after: String,
    },
    #[error("{label} {address} has no bytecode at block {block}")]
    MissingCode {
        label: String,
        address: String,
        block: u64,
    },
    #[error("invalid ABI response for {function}: {message}")]
    Abi {
        function: &'static str,
        message: String,
    },
    #[error("invalid eth_call result: {0}")]
    InvalidCallResult(String),
    #[error("uint256 overflow for {0}")]
    Uint256Overflow(&'static str),
    #[error("invalid incident configuration: {0}")]
    InvalidConfiguration(String),
    #[error("invalid pool topology: {0}")]
    InvalidPoolTopology(String),
    #[error("pool {pool} reports asset {actual}, expected {expected}")]
    PoolAssetMismatch {
        pool: Address,
        actual: Address,
        expected: Address,
    },
    #[error("invalid oracle {oracle}: {message}")]
    InvalidOracle { oracle: Address, message: String },
    #[error("invalid conversion {address}: {message}")]
    InvalidConversion { address: Address, message: String },
    #[error("cannot decode {event} at block {block} log {index}: {message}")]
    EventDecode {
        event: &'static str,
        block: u64,
        index: u64,
        message: String,
    },
    #[error("history replay underflow for {asset} at block {block}")]
    ReplayUnderflow { asset: Address, block: u64 },
    #[error(
        "unsupported token balance semantics for {asset}: replay ended at {replayed}, balanceOf at block {block} is {actual}"
    )]
    BalanceReplayMismatch {
        asset: Address,
        replayed: BigUint,
        actual: BigUint,
        block: u64,
    },
    #[error("ERC1155 TransferBatch ids/values length mismatch")]
    BatchLengthMismatch,
}

pub fn quantity(value: &Value, field: &'static str) -> Result<u64, ChainError> {
    let raw = value
        .as_str()
        .and_then(|value| value.strip_prefix("0x"))
        .filter(|value| !value.is_empty())
        .ok_or(ChainError::InvalidQuantity(field))?;
    u64::from_str_radix(raw, 16).map_err(|_| ChainError::InvalidQuantity(field))
}

fn block_hash(value: &Value) -> Result<String, ChainError> {
    let hash = value
        .as_str()
        .and_then(|value| value.strip_prefix("0x"))
        .filter(|value| value.len() == 64 && hex::decode(value).is_ok())
        .ok_or_else(|| ChainError::InvalidBlock("missing or malformed hash".to_owned()))?;
    Ok(format!("0x{}", hash.to_ascii_lowercase()))
}

async fn block<R: Rpc + ?Sized>(
    rpc: &R,
    tag: &str,
    expected_number: Option<u64>,
) -> Result<BlockAnchor, ChainError> {
    let value = rpc
        .request("eth_getBlockByNumber", json!([tag, false]))
        .await?;
    if value.is_null() {
        return Err(ChainError::InvalidBlock(format!("block {tag} not found")));
    }
    let number = quantity(&value["number"], "block.number")?;
    if let Some(expected) = expected_number
        && expected != number
    {
        return Err(ChainError::InvalidBlock(format!(
            "requested block {expected} but provider returned {number}"
        )));
    }
    Ok(BlockAnchor {
        number,
        timestamp: quantity(&value["timestamp"], "block.timestamp")?,
        hash: block_hash(&value["hash"])?,
    })
}

pub async fn block_by_number<R: Rpc + ?Sized>(
    rpc: &R,
    number: u64,
) -> Result<BlockAnchor, ChainError> {
    block(rpc, &format!("0x{number:x}"), Some(number)).await
}

pub async fn finalized_block<R: Rpc + ?Sized>(rpc: &R) -> Result<BlockAnchor, ChainError> {
    block(rpc, "finalized", None).await
}

pub async fn latest_block<R: Rpc + ?Sized>(rpc: &R) -> Result<BlockAnchor, ChainError> {
    block(rpc, "latest", None).await
}

pub async fn chain_id<R: Rpc + ?Sized>(rpc: &R) -> Result<u64, ChainError> {
    let value = rpc.request("eth_chainId", json!([])).await?;
    quantity(&value, "chainId")
}

pub async fn block_at_or_before_timestamp<R: Rpc + ?Sized>(
    rpc: &R,
    timestamp: u64,
    upper_bound: u64,
) -> Result<u64, ChainError> {
    let head = block_by_number(rpc, upper_bound).await?;
    if head.timestamp < timestamp {
        return Err(ChainError::WindowNotFinalized {
            deadline: timestamp,
            head: head.number,
            timestamp: head.timestamp,
        });
    }
    let mut low = 1u64;
    let mut high = upper_bound;
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        let candidate = block_by_number(rpc, middle).await?;
        if candidate.timestamp <= timestamp {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    Ok(low)
}

pub async fn finalized_settlement_anchors<R: Rpc + ?Sized>(
    rpc: &R,
    reference_block: u64,
    open_block: u64,
    window_end_timestamp: u64,
) -> Result<SettlementAnchors, ChainError> {
    let finalized = finalized_block(rpc).await?;
    if finalized.timestamp < window_end_timestamp {
        return Err(ChainError::WindowNotFinalized {
            deadline: window_end_timestamp,
            head: finalized.number,
            timestamp: finalized.timestamp,
        });
    }
    if reference_block > finalized.number || open_block > finalized.number {
        return Err(ChainError::AnchorNotFinalized {
            reference: reference_block,
            open: open_block,
            head: finalized.number,
        });
    }
    let window_end_block =
        block_at_or_before_timestamp(rpc, window_end_timestamp, finalized.number).await?;
    Ok(SettlementAnchors {
        reference: block_by_number(rpc, reference_block).await?,
        open: block_by_number(rpc, open_block).await?,
        window_end: block_by_number(rpc, window_end_block).await?,
        finalized_head: finalized,
    })
}

pub async fn assert_anchors_unchanged<R: Rpc + ?Sized>(
    rpc: &R,
    anchors: &SettlementAnchors,
) -> Result<(), ChainError> {
    for (name, expected) in [
        ("reference", &anchors.reference),
        ("open", &anchors.open),
        ("windowEnd", &anchors.window_end),
        ("finalizedHead", &anchors.finalized_head),
    ] {
        let actual = block_by_number(rpc, expected.number).await?;
        if actual.hash != expected.hash {
            return Err(ChainError::AnchorChanged {
                name,
                block: expected.number,
                before: expected.hash.clone(),
                after: actual.hash,
            });
        }
    }
    Ok(())
}

pub async fn assert_contract_code_at<R: Rpc + ?Sized>(
    rpc: &R,
    address: &str,
    label: &str,
    block_number: u64,
) -> Result<(), ChainError> {
    let code = rpc
        .request(
            "eth_getCode",
            json!([address, format!("0x{block_number:x}")]),
        )
        .await?;
    if code
        .as_str()
        .is_none_or(|code| code == "0x" || code.is_empty())
    {
        return Err(ChainError::MissingCode {
            label: label.to_owned(),
            address: address.to_owned(),
            block: block_number,
        });
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Incident {
    pub insured_token: Address,
    pub resolved_at: u64,
    pub reference_block: u64,
    pub open_block: u64,
    pub phase_deadline: u64,
    pub root: String,
    pub unresolved_claims: BigUint,
    pub claim_set_hash: String,
    pub tee_pcr_hash: String,
    pub protocol_fee_share_bps: BigUint,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettlementParams {
    pub twap_lookback_blocks: u64,
    pub holding_margin_blocks: u64,
    pub sample_step_blocks: u64,
}

pub use usd8_score_core::RatePoint;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScoredToken {
    pub token: Address,
    pub decimals: u8,
    pub rates: Vec<RatePoint>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScoreConfig {
    pub params: SettlementParams,
    pub scored_tokens: Vec<ScoredToken>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncidentConfig {
    pub coverage_bps: BigUint,
    pub underlying_price_oracle: Address,
    pub conversion_address: Address,
    pub conversion_call_data: Vec<u8>,
    pub params: SettlementParams,
    pub scored_tokens: Vec<ScoredToken>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolTopology {
    pub assets: Vec<Address>,
    pub pool_addrs: Vec<Address>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PoolState {
    pub asset: Address,
    pub pool: Address,
    pub balance: BigUint,
    pub asset_usd: BigUint,
    pub asset_decimals: u8,
}

fn from_alloy(value: AlloyAddress) -> Address {
    Address::from_bytes(value.into_array())
}

fn to_alloy(value: Address) -> AlloyAddress {
    AlloyAddress::from_slice(value.as_slice())
}

fn u256_to_big(value: U256) -> BigUint {
    BigUint::from_bytes_be(&value.to_be_bytes::<32>())
}

fn u256_to_u64(value: U256, field: &'static str) -> Result<u64, ChainError> {
    u256_to_big(value)
        .to_u64()
        .ok_or(ChainError::Uint256Overflow(field))
}

fn big_to_u256(value: &BigUint, field: &'static str) -> Result<U256, ChainError> {
    let bytes = value.to_bytes_be();
    if bytes.len() > 32 {
        return Err(ChainError::Uint256Overflow(field));
    }
    Ok(U256::from_be_slice(&bytes))
}

fn decode_call_result(value: Value) -> Result<Vec<u8>, ChainError> {
    let encoded = value
        .as_str()
        .and_then(|value| value.strip_prefix("0x"))
        .filter(|value| value.len().is_multiple_of(2))
        .ok_or_else(|| {
            ChainError::InvalidCallResult("result is not 0x-prefixed even-length hex".to_owned())
        })?;
    hex::decode(encoded)
        .map_err(|_| ChainError::InvalidCallResult("result is not valid hex".to_owned()))
}

pub async fn raw_call<R: Rpc + ?Sized>(
    rpc: &R,
    to: Address,
    data: &[u8],
    block_number: Option<u64>,
) -> Result<Vec<u8>, ChainError> {
    let tag = block_number
        .map(|number| format!("0x{number:x}"))
        .unwrap_or_else(|| "latest".to_owned());
    let result = rpc
        .request(
            "eth_call",
            json!([{
                "to": to.to_string(),
                "data": format!("0x{}", hex::encode(data))
            }, tag]),
        )
        .await?;
    decode_call_result(result)
}

pub async fn contract_call<R, C>(
    rpc: &R,
    to: Address,
    call: &C,
    block_number: Option<u64>,
) -> Result<C::Return, ChainError>
where
    R: Rpc + ?Sized,
    C: SolCall,
{
    let data = raw_call(rpc, to, &call.abi_encode(), block_number).await?;
    C::abi_decode_returns_validate(&data).map_err(|error| ChainError::Abi {
        function: C::SIGNATURE,
        message: error.to_string(),
    })
}

/// Calls per Multicall3 request, and accounts per transfer filter.
const ACCOUNTS_PER_READ: usize = 64;
const MULTICALL3: AlloyAddress = address!("ca11bde05977b3631167028862be2a173976ca11");

pub fn read_call<C: SolCall>(target: Address, call: C) -> IMulticall3::Call3 {
    IMulticall3::Call3 {
        target: AlloyAddress::from(target.into_bytes()),
        allowFailure: false,
        callData: call.abi_encode().into(),
    }
}

pub fn decode_read<C: SolCall>(data: &[u8]) -> Result<C::Return, crate::chain::ChainError> {
    let value =
        C::abi_decode_returns_validate(data).map_err(|error| crate::chain::ChainError::Abi {
            function: C::SIGNATURE,
            message: error.to_string(),
        })?;
    // Alloy validates types but permits trailing bytes; require the exact ABI
    // encoding for both the aggregate envelope and each target's return value.
    if C::abi_encode_returns(&value) != data {
        return Err(crate::chain::ChainError::Abi {
            function: C::SIGNATURE,
            message: "non-canonical or trailing return data".to_owned(),
        });
    }
    Ok(value)
}

/// Read reviewed caller-independent protocol getters at one pinned block.
/// Empty plans do no I/O; a single read stays direct (not a fallback). Larger
/// plans are deterministic chunks of 64, with at most 32 KiB of ABI request data.
/// Hex doubles this to 64 KiB JSON data, well below the 16 MiB HttpRpc response
/// ceiling. Dynamic return sizes cannot be predicted: the unchanged transport
/// byte cap and timeout remain authoritative; oversized/reverted calls abort,
/// never retry with smaller chunks or another provider. Callers must exact-decode
/// every returned item with decode_read before using any result.
pub async fn aggregate_reads<R: Rpc + ?Sized>(
    rpc: &R,
    calls: Vec<IMulticall3::Call3>,
    block: u64,
) -> Result<Vec<Bytes>, ChainError> {
    let mut output = Vec::with_capacity(calls.len());
    for plan in read_plans(calls)? {
        let data = raw_call(rpc, plan.target, &plan.data, Some(block)).await?;
        plan.decode(data, &mut output)?;
    }
    Ok(output)
}

/// [`aggregate_reads`] at many blocks, several blocks per HTTP request.
async fn aggregate_reads_at_blocks<R: Rpc + ?Sized>(
    rpc: &R,
    plans: &[ReadPlan],
    blocks: &[u64],
) -> Result<Vec<Vec<Bytes>>, ChainError> {
    let mut output = vec![Vec::new(); blocks.len()];
    for plan in plans {
        let call = json!({
            "to": plan.target.to_string(),
            "data": format!("0x{}", hex::encode(&plan.data)),
        });
        let params = blocks
            .iter()
            .map(|block| json!([call, format!("0x{block:x}")]))
            .collect();
        match rpc.batch_request("eth_call", params).await {
            Ok(answers) if answers.len() == blocks.len() => {
                for (answer, output) in answers.into_iter().zip(&mut output) {
                    plan.decode(decode_call_result(answer)?, output)?;
                }
            }
            // One failed member fails a batch. Asked for one by one, each has its own retries.
            _ => {
                for (block, output) in blocks.iter().zip(&mut output) {
                    let data = raw_call(rpc, plan.target, &plan.data, Some(*block)).await?;
                    plan.decode(data, output)?;
                }
            }
        }
    }
    Ok(output)
}

/// One `eth_call`: a single getter directly, or several through Multicall3.
struct ReadPlan {
    target: Address,
    data: Vec<u8>,
    calls: Vec<IMulticall3::Call3>,
}

/// Checks the whole plan before any I/O.
fn read_plans(calls: Vec<IMulticall3::Call3>) -> Result<Vec<ReadPlan>, ChainError> {
    const MAX_INPUT_BYTES: usize = 32 * 1024;
    if calls
        .iter()
        .any(|call| call.allowFailure || call.callData.len() < 4)
    {
        return Err(ChainError::InvalidCallResult(
            "invalid required read plan".to_owned(),
        ));
    }
    calls
        .chunks(ACCOUNTS_PER_READ)
        .map(|chunk| {
            let calls = chunk.to_vec();
            // aggregate3 is payable, but this is eth_call, never a transaction.
            let (target, data) = match chunk {
                [single] => (single.target, single.callData.to_vec()),
                _ => (
                    MULTICALL3,
                    IMulticall3::aggregate3Call {
                        calls: calls.clone(),
                    }
                    .abi_encode(),
                ),
            };
            if data.len() > MAX_INPUT_BYTES {
                return Err(ChainError::InvalidCallResult(
                    "Multicall3 request byte cap exceeded".to_owned(),
                ));
            }
            Ok(ReadPlan {
                target: from_alloy(target),
                data,
                calls,
            })
        })
        .collect()
}

impl ReadPlan {
    fn decode(&self, data: Vec<u8>, output: &mut Vec<Bytes>) -> Result<(), ChainError> {
        if self.calls.len() == 1 {
            if data.is_empty() {
                return Err(ChainError::InvalidCallResult(
                    "empty required read".to_owned(),
                ));
            }
            output.push(data.into());
            return Ok(());
        }
        let results = decode_read::<IMulticall3::aggregate3Call>(&data)?;
        if results.len() != self.calls.len() {
            return Err(ChainError::InvalidCallResult(
                "Multicall3 result count mismatch".to_owned(),
            ));
        }
        for (result, input) in results.into_iter().zip(&self.calls) {
            if !result.success || result.returnData.is_empty() {
                return Err(ChainError::InvalidCallResult(format!(
                    "Multicall3 failed or empty subcall to {:#x} selector 0x{}",
                    input.target,
                    hex::encode(&input.callData[..4]),
                )));
            }
            output.push(result.returnData);
        }
        Ok(())
    }
}

pub async fn defi_insurance_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    block_number: Option<u64>,
) -> Result<Address, ChainError> {
    Ok(from_alloy(
        contract_call(
            rpc,
            registry,
            &IRegistry::defiInsuranceCall {},
            block_number,
        )
        .await?,
    ))
}

/// Reciprocal bindings for a caller-supplied trusted protocol identity.
pub async fn protocol_bindings_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    defi_insurance: Address,
    block: u64,
) -> Result<(Address, Address), ChainError> {
    let reads = aggregate_reads(
        rpc,
        vec![
            read_call(registry, IRegistry::defiInsuranceCall {}),
            read_call(defi_insurance, IDefiInsurance::registryCall {}),
        ],
        block,
    )
    .await?;
    Ok((
        from_alloy(decode_read::<IRegistry::defiInsuranceCall>(&reads[0])?),
        from_alloy(decode_read::<IDefiInsurance::registryCall>(&reads[1])?),
    ))
}

/// Both getters are caller-independent incident/signer storage, not permission
/// checks on msg.sender. Keep historical execution evidence separate from this
/// current finalized signer lookup.
pub async fn incident_pools_and_signer_at<R: Rpc + ?Sized>(
    rpc: &R,
    defi_insurance: Address,
    incident_id: &BigUint,
    signer: Address,
    block: u64,
) -> Result<(Vec<Address>, bool), ChainError> {
    let reads = aggregate_reads(
        rpc,
        vec![
            read_call(
                defi_insurance,
                IDefiInsurance::incidentPoolsCall {
                    incidentId: big_to_u256(incident_id, "incidentId")?,
                },
            ),
            read_call(
                defi_insurance,
                IDefiInsurance::isTeeSignerCall {
                    signer: to_alloy(signer),
                },
            ),
        ],
        block,
    )
    .await?;
    Ok((
        decode_read::<IDefiInsurance::incidentPoolsCall>(&reads[0])?
            .into_iter()
            .map(from_alloy)
            .collect(),
        decode_read::<IDefiInsurance::isTeeSignerCall>(&reads[1])?,
    ))
}

pub async fn derive_bootstrap_config_at<R: Rpc + ?Sized>(
    rpc: &R,
    chain_id: u64,
    registry: Address,
    expected_defi_insurance: Address,
    block_number: u64,
) -> Result<BootstrapConfig, ChainError> {
    let defi_insurance = defi_insurance_at(rpc, registry, Some(block_number)).await?;
    if defi_insurance != expected_defi_insurance {
        return Err(ChainError::InvalidConfiguration(format!(
            "Registry defiInsurance changed at block {block_number}: expected {expected_defi_insurance}, got {defi_insurance}"
        )));
    }
    let reads = aggregate_reads(
        rpc,
        vec![
            read_call(defi_insurance, IDefiInsurance::registryCall {}),
            read_call(registry, IRegistry::boosterConfigCall {}),
            read_call(registry, IRegistry::coverPoolsCall {}),
            read_call(registry, IRegistry::maxOracleStalenessCall {}),
        ],
        block_number,
    )
    .await?;
    let reverse_registry = from_alloy(decode_read::<IDefiInsurance::registryCall>(&reads[0])?);
    if reverse_registry != registry {
        return Err(ChainError::InvalidConfiguration(format!(
            "DefiInsurance registry mismatch: expected {registry}, got {reverse_registry}"
        )));
    }
    let booster = decode_read::<IRegistry::boosterConfigCall>(&reads[1])?;
    let booster_id = booster.tokenId;
    let booster_boost_bps = u64::from(booster.boostBps);
    let assets = decode_read::<IRegistry::coverPoolsCall>(&reads[2])?.assets;
    let max_oracle_staleness = decode_read::<IRegistry::maxOracleStalenessCall>(&reads[3])?;
    let feed_reads = aggregate_reads(
        rpc,
        assets
            .iter()
            .map(|asset| read_call(registry, IRegistry::assetUsdFeedCall { asset: *asset }))
            .collect(),
        block_number,
    )
    .await?;
    let mut feeds = BTreeMap::new();
    for (asset, data) in assets.into_iter().zip(feed_reads) {
        feeds.insert(
            from_alloy(asset),
            from_alloy(decode_read::<IRegistry::assetUsdFeedCall>(&data)?),
        );
    }
    BootstrapConfig::derived(
        chain_id,
        registry,
        defi_insurance,
        booster_id,
        booster_boost_bps,
        feeds,
        max_oracle_staleness,
    )
    .map_err(|error| ChainError::InvalidConfiguration(error.to_string()))
}

pub async fn incident_at<R: Rpc + ?Sized>(
    rpc: &R,
    defi_insurance: Address,
    incident_id: BigUint,
    block_number: Option<u64>,
) -> Result<Incident, ChainError> {
    let result = contract_call(
        rpc,
        defi_insurance,
        &IDefiInsurance::incidentsCall {
            incidentId: big_to_u256(&incident_id, "incidentId")?,
        },
        block_number,
    )
    .await?;
    Ok(Incident {
        insured_token: from_alloy(result.insuredToken),
        resolved_at: result.resolvedAt,
        reference_block: result.referenceBlock,
        open_block: result.openBlock,
        phase_deadline: result.phaseDeadline,
        root: format!("{:#x}", result.root),
        unresolved_claims: u256_to_big(result.unresolvedClaims),
        claim_set_hash: format!("{:#x}", result.claimSetHash),
        tee_pcr_hash: format!("{:#x}", result.teePcrHash),
        protocol_fee_share_bps: BigUint::from(result.protocolFeeShareBps),
    })
}

pub async fn incident_claim_deadline_at<R: Rpc + ?Sized>(
    rpc: &R,
    defi_insurance: Address,
    incident_id: &BigUint,
    open_block: u64,
) -> Result<u64, ChainError> {
    let phase_window = contract_call(
        rpc,
        defi_insurance,
        &IDefiInsurance::incidentPhaseWindowCall {
            incidentId: big_to_u256(incident_id, "incidentId")?,
        },
        Some(open_block),
    )
    .await?;
    let opened_at = block_by_number(rpc, open_block).await?.timestamp;
    opened_at.checked_add(phase_window).ok_or_else(|| {
        ChainError::InvalidConfiguration(format!(
            "claim deadline overflow: open timestamp {opened_at}, phase window {phase_window}"
        ))
    })
}

pub async fn decimals_at<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    block_number: u64,
) -> Result<u8, ChainError> {
    contract_call(rpc, token, &IERC20::decimalsCall {}, Some(block_number)).await
}

pub async fn balance_of_at<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    account: Address,
    block_number: u64,
) -> Result<BigUint, ChainError> {
    let value = contract_call(
        rpc,
        token,
        &IERC20::balanceOfCall {
            account: to_alloy(account),
        },
        Some(block_number),
    )
    .await?;
    Ok(u256_to_big(value))
}

pub async fn erc1155_balance_of_at<R: Rpc + ?Sized>(
    rpc: &R,
    collection: Address,
    account: Address,
    id: &BigUint,
    block_number: u64,
) -> Result<BigUint, ChainError> {
    let value = contract_call(
        rpc,
        collection,
        &IERC1155::balanceOfCall {
            account: to_alloy(account),
            id: big_to_u256(id, "ERC1155 id")?,
        },
        Some(block_number),
    )
    .await?;
    Ok(u256_to_big(value))
}

/// `balanceOf` for every account at one block, in Multicall3 batches.
pub async fn balances_at<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    accounts: &BTreeSet<Address>,
    block_number: u64,
) -> Result<BTreeMap<Address, BigUint>, ChainError> {
    let asset = Asset::Erc20(token);
    asset.balances_at(rpc, accounts, block_number).await
}

pub async fn spent_score_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    account: Address,
    block_number: u64,
) -> Result<BigUint, ChainError> {
    let value = contract_call(
        rpc,
        registry,
        &IRegistry::scoreSpentCall {
            account: to_alloy(account),
        },
        Some(block_number),
    )
    .await?;
    Ok(u256_to_big(value))
}

/// Registry scoreSpent is a storage mapping keyed by account, not msg.sender.
pub async fn spent_scores_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    accounts: &BTreeSet<Address>,
    block_number: u64,
) -> Result<BTreeMap<Address, BigUint>, ChainError> {
    let reads = aggregate_reads(
        rpc,
        accounts
            .iter()
            .map(|account| {
                read_call(
                    registry,
                    IRegistry::scoreSpentCall {
                        account: to_alloy(*account),
                    },
                )
            })
            .collect(),
        block_number,
    )
    .await?;
    accounts
        .iter()
        .copied()
        .zip(reads)
        .map(|(account, data)| {
            Ok((
                account,
                u256_to_big(decode_read::<IRegistry::scoreSpentCall>(&data)?),
            ))
        })
        .collect()
}

pub async fn incident_tee_pcr_hash_at<R: Rpc + ?Sized>(
    rpc: &R,
    defi_insurance: Address,
    incident_id: &BigUint,
    block_number: u64,
) -> Result<String, ChainError> {
    let incident =
        incident_at(rpc, defi_insurance, incident_id.clone(), Some(block_number)).await?;
    if incident.tee_pcr_hash == format!("0x{}", "0".repeat(64)) {
        return Err(ChainError::InvalidConfiguration(
            "incident teePcrHash is zero".to_owned(),
        ));
    }
    Ok(incident.tee_pcr_hash)
}

pub async fn max_cover_pool_payout_bps_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    block_number: u64,
) -> Result<BigUint, ChainError> {
    let value = contract_call(
        rpc,
        registry,
        &IRegistry::maxCoverPoolPayoutBpsCall {},
        Some(block_number),
    )
    .await?;
    Ok(u256_to_big(value))
}

pub async fn incident_config_at<R: Rpc + ?Sized>(
    rpc: &R,
    config: &BootstrapConfig,
    insured_token: Address,
    open_block: u64,
) -> Result<IncidentConfig, ChainError> {
    let reads = aggregate_reads(
        rpc,
        vec![
            read_call(
                config.defi_insurance,
                IDefiInsurance::getInsuredTokenCall {
                    token: to_alloy(insured_token),
                },
            ),
            read_call(
                config.defi_insurance,
                IDefiInsurance::settlementParamsCall {},
            ),
            read_call(config.registry, IRegistry::getScoredTokensCall {}),
        ],
        open_block,
    )
    .await?;
    let insured = decode_read::<IDefiInsurance::getInsuredTokenCall>(&reads[0])?;
    if insured.maxCoverageBps == 0 || insured.maxCoverageBps > 10_000 {
        return Err(ChainError::InvalidConfiguration(
            "maxCoverageBps must be in 1..=10000 at open block".to_owned(),
        ));
    }
    if insured.underlyingPriceOracle.is_zero() {
        return Err(ChainError::InvalidConfiguration(
            "underlyingPriceOracle is zero".to_owned(),
        ));
    }
    let score_config = complete_score_config(
        rpc,
        config.registry,
        open_block,
        decode_read::<IDefiInsurance::settlementParamsCall>(&reads[1])?,
        decode_read::<IRegistry::getScoredTokensCall>(&reads[2])?,
    )
    .await?;

    Ok(IncidentConfig {
        coverage_bps: BigUint::from(insured.maxCoverageBps),
        underlying_price_oracle: from_alloy(insured.underlyingPriceOracle),
        conversion_address: from_alloy(insured.underlyingConversionAddress),
        conversion_call_data: insured.underlyingConversionCallData.to_vec(),
        params: score_config.params,
        scored_tokens: score_config.scored_tokens,
    })
}

pub async fn score_config_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    defi_insurance: Address,
    block_number: u64,
) -> Result<ScoreConfig, ChainError> {
    let reads = aggregate_reads(
        rpc,
        vec![
            read_call(defi_insurance, IDefiInsurance::settlementParamsCall {}),
            read_call(registry, IRegistry::getScoredTokensCall {}),
        ],
        block_number,
    )
    .await?;
    complete_score_config(
        rpc,
        registry,
        block_number,
        decode_read::<IDefiInsurance::settlementParamsCall>(&reads[0])?,
        decode_read::<IRegistry::getScoredTokensCall>(&reads[1])?,
    )
    .await
}

/// A score consumer needs both its configuration and spent score at the same
/// finalized block. Only protocol storage getters are aggregated; arbitrary
/// scored-token decimals/balances retain their original direct caller.
pub async fn score_config_and_spent_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    defi_insurance: Address,
    account: Address,
    block_number: u64,
) -> Result<(ScoreConfig, BigUint), ChainError> {
    let reads = aggregate_reads(
        rpc,
        vec![
            read_call(defi_insurance, IDefiInsurance::settlementParamsCall {}),
            read_call(registry, IRegistry::getScoredTokensCall {}),
            read_call(
                registry,
                IRegistry::scoreSpentCall {
                    account: to_alloy(account),
                },
            ),
        ],
        block_number,
    )
    .await?;
    let spent = u256_to_big(decode_read::<IRegistry::scoreSpentCall>(&reads[2])?);
    let config = complete_score_config(
        rpc,
        registry,
        block_number,
        decode_read::<IDefiInsurance::settlementParamsCall>(&reads[0])?,
        decode_read::<IRegistry::getScoredTokensCall>(&reads[1])?,
    )
    .await?;
    Ok((config, spent))
}

async fn complete_score_config<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    block_number: u64,
    params: IDefiInsurance::settlementParamsReturn,
    token_addresses: Vec<AlloyAddress>,
) -> Result<ScoreConfig, ChainError> {
    if params.sampleStepBlocks == 0 {
        return Err(ChainError::InvalidConfiguration(
            "sampleStepBlocks is zero".to_owned(),
        ));
    }
    let histories = aggregate_reads(
        rpc,
        token_addresses
            .iter()
            .map(|token| {
                read_call(
                    registry,
                    IRegistry::getScoredRateHistoryCall { token: *token },
                )
            })
            .collect(),
        block_number,
    )
    .await?;
    let mut seen = HashSet::new();
    let mut scored_tokens = Vec::with_capacity(token_addresses.len());
    for (token, data) in token_addresses.into_iter().zip(histories) {
        let token = from_alloy(token);
        if !seen.insert(token) {
            return Err(ChainError::InvalidConfiguration(format!(
                "duplicate scored token {token}"
            )));
        }
        let rates = decode_read::<IRegistry::getScoredRateHistoryCall>(&data)?;
        if rates.is_empty() {
            return Err(ChainError::InvalidConfiguration(format!(
                "scored token {token} has no rate history"
            )));
        }
        let mut previous = None;
        let rates = rates
            .into_iter()
            .map(|point| {
                if previous.is_some_and(|block| point.fromBlock <= block) {
                    return Err(ChainError::InvalidConfiguration(format!(
                        "rate history for {token} is not strictly ascending"
                    )));
                }
                previous = Some(point.fromBlock);
                Ok(RatePoint {
                    from_block: point.fromBlock,
                    rate: BigUint::from(point.rate),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        scored_tokens.push(ScoredToken {
            token,
            decimals: decimals_at(rpc, token, block_number).await?,
            rates,
        });
    }

    Ok(ScoreConfig {
        params: SettlementParams {
            twap_lookback_blocks: params.twapLookbackBlocks,
            holding_margin_blocks: params.minHoldingRequired,
            sample_step_blocks: params.sampleStepBlocks,
        },
        scored_tokens,
    })
}

pub struct PoolPolicy {
    pub topology: PoolTopology,
    pub max_payout_bps: BigUint,
    pub booster: Option<IRegistry::boosterConfigReturn>,
}

pub async fn pool_policy_at<R: Rpc + ?Sized>(
    rpc: &R,
    config: &BootstrapConfig,
    block: u64,
    include_booster: bool,
) -> Result<PoolPolicy, ChainError> {
    let mut calls = vec![
        read_call(config.registry, IRegistry::coverPoolsCall {}),
        read_call(config.registry, IRegistry::maxCoverPoolPayoutBpsCall {}),
    ];
    if include_booster {
        calls.push(read_call(config.registry, IRegistry::boosterConfigCall {}));
    }
    let reads = aggregate_reads(rpc, calls, block).await?;
    Ok(PoolPolicy {
        topology: decode_pool_topology(decode_read::<IRegistry::coverPoolsCall>(&reads[0])?)?,
        max_payout_bps: u256_to_big(decode_read::<IRegistry::maxCoverPoolPayoutBpsCall>(
            &reads[1],
        )?),
        booster: if include_booster {
            Some(decode_read::<IRegistry::boosterConfigCall>(&reads[2])?)
        } else {
            None
        },
    })
}

pub async fn pools_at<R: Rpc + ?Sized>(
    rpc: &R,
    config: &BootstrapConfig,
    block_number: u64,
) -> Result<PoolTopology, ChainError> {
    let result = contract_call(
        rpc,
        config.registry,
        &IRegistry::coverPoolsCall {},
        Some(block_number),
    )
    .await?;
    decode_pool_topology(result)
}

fn decode_pool_topology(result: IRegistry::coverPoolsReturn) -> Result<PoolTopology, ChainError> {
    if result.assets.len() != result.poolAddrs.len() {
        return Err(ChainError::InvalidPoolTopology(format!(
            "{} assets but {} pools",
            result.assets.len(),
            result.poolAddrs.len()
        )));
    }
    let assets = result
        .assets
        .into_iter()
        .map(from_alloy)
        .collect::<Vec<_>>();
    let pool_addrs = result
        .poolAddrs
        .into_iter()
        .map(from_alloy)
        .collect::<Vec<_>>();
    let unique_assets = assets.iter().copied().collect::<HashSet<_>>();
    let unique_pools = pool_addrs.iter().copied().collect::<HashSet<_>>();
    if unique_assets.len() != assets.len() || unique_pools.len() != pool_addrs.len() {
        return Err(ChainError::InvalidPoolTopology(
            "duplicate asset or pool".to_owned(),
        ));
    }
    Ok(PoolTopology { assets, pool_addrs })
}

/// Direct conversion calls at distinct numeric block tags in one HTTP batch.
/// Unlike Multicall3 this preserves the caller context of each recipe.
pub async fn ratios_at<R: Rpc + ?Sized>(
    rpc: &R,
    conversion_address: Address,
    conversion_call_data: &[u8],
    blocks: &[u64],
) -> Result<Vec<BigUint>, ChainError> {
    if conversion_address.is_zero() {
        return Ok(vec![
            BigUint::from(1_000_000_000_000_000_000u64);
            blocks.len()
        ]);
    }
    if blocks.is_empty() || blocks.len() > 256 || conversion_call_data.len() > 16 * 1024 {
        return Err(crate::rpc::RpcError::InvalidBatch.into());
    }
    let data = format!("0x{}", hex::encode(conversion_call_data));
    let params = blocks
        .iter()
        .map(|block| {
            json!([{
        "to": conversion_address.to_string(), "data": data
    }, format!("0x{block:x}")])
        })
        .collect();
    let results = rpc.batch_request("eth_call", params).await?;
    if results.len() != blocks.len() {
        return Err(crate::rpc::RpcError::InvalidResponse {
            method: "eth_call".into(),
            message: "conversion batch result count mismatch".into(),
        }
        .into());
    }
    results
        .into_iter()
        .map(|result| decode_ratio(conversion_address, &decode_call_result(result)?))
        .collect()
}

pub async fn ratio_at<R: Rpc + ?Sized>(
    rpc: &R,
    conversion_address: Address,
    conversion_call_data: &[u8],
    block_number: u64,
) -> Result<BigUint, ChainError> {
    if conversion_address.is_zero() {
        return Ok(BigUint::from(1_000_000_000_000_000_000u64));
    }
    let result = raw_call(
        rpc,
        conversion_address,
        conversion_call_data,
        Some(block_number),
    )
    .await?;
    decode_ratio(conversion_address, &result)
}

fn decode_ratio(conversion_address: Address, result: &[u8]) -> Result<BigUint, ChainError> {
    if result.len() != 32 {
        return Err(ChainError::InvalidConversion {
            address: conversion_address,
            message: "returned malformed uint256 data".to_owned(),
        });
    }
    let ratio = BigUint::from_bytes_be(result);
    if ratio == BigUint::from(0u8) {
        return Err(ChainError::InvalidConversion {
            address: conversion_address,
            message: "returned non-positive ratio".to_owned(),
        });
    }
    Ok(ratio)
}

pub async fn price_usd_1e18<R: Rpc + ?Sized>(
    rpc: &R,
    oracle: Address,
    block_number: u64,
    max_staleness: u64,
) -> Result<BigUint, ChainError> {
    let round = contract_call(
        rpc,
        oracle,
        &IAggregatorV3::latestRoundDataCall {},
        Some(block_number),
    )
    .await?;
    if round.answer.is_negative() || round.answer.is_zero() {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: "returned non-positive price".to_owned(),
        });
    }
    let started_at = u256_to_u64(round.startedAt, "oracle.startedAt")?;
    let updated_at = u256_to_u64(round.updatedAt, "oracle.updatedAt")?;
    if started_at == 0 || updated_at == 0 {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: "round incomplete".to_owned(),
        });
    }
    if started_at > updated_at {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: format!("startedAt {started_at} is after updatedAt {updated_at}"),
        });
    }
    if round.answeredInRound < round.roundId {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: "answeredInRound is older than roundId".to_owned(),
        });
    }
    let block_timestamp = block_by_number(rpc, block_number).await?.timestamp;
    if updated_at > block_timestamp {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: format!(
                "updatedAt {updated_at} is later than pinned block ts {block_timestamp}"
            ),
        });
    }
    if block_timestamp - updated_at > max_staleness {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: format!("stale at pinned block timestamp {block_timestamp}"),
        });
    }
    let decimals = contract_call(
        rpc,
        oracle,
        &IAggregatorV3::decimalsCall {},
        Some(block_number),
    )
    .await?;
    let answer = u256_to_big(round.answer.unsigned_abs());
    let scaled = if decimals <= 18 {
        answer * BigUint::from(10u8).pow(u32::from(18 - decimals))
    } else {
        answer / BigUint::from(10u8).pow(u32::from(decimals - 18))
    };
    if scaled == BigUint::from(0u8) {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: "normalized price rounds to zero".to_owned(),
        });
    }
    Ok(scaled)
}

/// Blocks sampled for one settlement USD price: a reading every
/// `sample_step_blocks` across the `twap_blocks` ending at the pinned block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PriceWindow {
    pub twap_blocks: u64,
    pub sample_step_blocks: u64,
}

/// Settlement USD prices use the Registry's incident-open TWAP window (24h
/// sampled hourly by default).
pub async fn settlement_price_window_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    block_number: u64,
) -> Result<PriceWindow, ChainError> {
    let config = contract_call(
        rpc,
        registry,
        &IRegistry::incidentOpenPriceConfigCall {},
        Some(block_number),
    )
    .await?;
    Ok(PriceWindow {
        twap_blocks: config.twapBlocks,
        sample_step_blocks: config.sampleStepBlocks,
    })
}

/// True when the chain itself gives no usable reading at a block: the oracle call
/// reverted, or its round failed the `price_usd_1e18` checks. Both are fixed by
/// chain state, so every run skips the same readings. Anything else (transport,
/// node or decoding failures) is not evidence about the oracle and stays fatal.
fn reading_unavailable(error: &ChainError) -> bool {
    match error {
        ChainError::InvalidOracle { .. } => true,
        ChainError::Rpc(RpcError::JsonRpc { code, message }) => {
            *code == 3 && message.starts_with("execution reverted")
        }
        _ => false,
    }
}

/// Settlement USD price: the median of the oracle readings in `window` ending at
/// `end_block`. One reading can be moved for a block; the median of the window
/// cannot, and it favours neither claimants nor cover-pool LPs. Every reading must
/// pass the `price_usd_1e18` checks at its own block. Unavailable readings (see
/// `reading_unavailable`) are skipped, so a brief oracle outage cannot block a
/// settlement, but at least two thirds of the window (16 of 24) must be usable.
pub async fn median_price_usd_1e18<R: Rpc + ?Sized>(
    rpc: &R,
    oracle: Address,
    end_block: u64,
    window: PriceWindow,
    max_staleness: u64,
) -> Result<BigUint, ChainError> {
    let PriceWindow {
        twap_blocks,
        sample_step_blocks,
    } = window;
    let samples = twap_blocks.checked_div(sample_step_blocks).unwrap_or(0);
    if samples == 0
        || samples > MAX_INCIDENT_OPEN_SAMPLES
        || (samples - 1) * sample_step_blocks > end_block
    {
        return Err(ChainError::InvalidConfiguration(format!(
            "invalid settlement price window: {twap_blocks} blocks, step {sample_step_blocks}, ending at block {end_block}"
        )));
    }
    let mut prices = Vec::new();
    for index in 0..samples {
        let block = end_block - index * sample_step_blocks;
        match price_usd_1e18(rpc, oracle, block, max_staleness).await {
            Ok(price) => prices.push(price),
            Err(error) if reading_unavailable(&error) => {}
            Err(error) => return Err(error),
        }
    }
    let required = (2 * samples).div_ceil(3);
    if (prices.len() as u64) < required {
        return Err(ChainError::InvalidOracle {
            oracle,
            message: format!(
                "only {} of {samples} settlement price readings are usable; {required} required",
                prices.len()
            ),
        });
    }
    prices.sort();
    let middle = prices.len() / 2;
    if prices.len() % 2 == 1 {
        Ok(prices.swap_remove(middle))
    } else {
        Ok((&prices[middle - 1] + &prices[middle]) / BigUint::from(2u8))
    }
}

pub async fn pool_state_at<R: Rpc + ?Sized>(
    rpc: &R,
    config: &BootstrapConfig,
    asset: Address,
    pool: Address,
    block_number: u64,
    price_window: PriceWindow,
    insured_token: Address,
) -> Result<PoolState, ChainError> {
    let mut states = pool_states_at(
        rpc,
        config,
        &[(asset, pool)],
        block_number,
        price_window,
        insured_token,
    )
    .await?;
    Ok(states.remove(0))
}

/// Pool accounting is local storage (SingleAssetCoverPool::totalAssets), and
/// asset() is the inherited ERC4626 storage getter. External token metadata and
/// configurable oracle feeds are deliberately NOT called through Multicall3.
/// `asset_usd` is the median over `price_window` ending at `block_number`.
///
/// Circular cover: a pool whose asset is `insured_token` cannot pay out for that
/// token's incident. It stays in the snapshot-aligned result (the contract
/// requires length parity) with zero balance, price and decimals, and neither its
/// USD feed nor its token metadata is read, so it cannot affect the settlement.
pub async fn pool_states_at<R: Rpc + ?Sized>(
    rpc: &R,
    config: &BootstrapConfig,
    pools: &[(Address, Address)],
    block_number: u64,
    price_window: PriceWindow,
    insured_token: Address,
) -> Result<Vec<PoolState>, ChainError> {
    let reads = aggregate_reads(
        rpc,
        pools
            .iter()
            .flat_map(|(_, pool)| {
                [
                    read_call(*pool, ISingleAssetCoverPool::assetCall {}),
                    read_call(*pool, ISingleAssetCoverPool::totalAssetsCall {}),
                ]
            })
            .collect(),
        block_number,
    )
    .await?;
    let mut states = Vec::with_capacity(pools.len());
    for ((asset, pool), pair) in pools.iter().copied().zip(reads.chunks_exact(2)) {
        let actual_asset = from_alloy(decode_read::<ISingleAssetCoverPool::assetCall>(&pair[0])?);
        if actual_asset != asset {
            return Err(ChainError::PoolAssetMismatch {
                pool,
                actual: actual_asset,
                expected: asset,
            });
        }
        if is_circular_pool(asset, insured_token) {
            states.push(PoolState {
                asset,
                pool,
                balance: BigUint::from(0u8),
                asset_usd: BigUint::from(0u8),
                asset_decimals: 0,
            });
            continue;
        }
        let balance = u256_to_big(decode_read::<ISingleAssetCoverPool::totalAssetsCall>(
            &pair[1],
        )?);
        let feed = config.asset_feed(asset).map_err(|_| {
            ChainError::InvalidPoolTopology(format!("missing USD feed for {asset}"))
        })?;
        states.push(PoolState {
            asset,
            pool,
            balance,
            asset_usd: median_price_usd_1e18(
                rpc,
                feed,
                block_number,
                price_window,
                config.max_oracle_staleness,
            )
            .await?,
            asset_decimals: decimals_at(rpc, asset, block_number).await?,
        });
    }
    Ok(states)
}

fn topic_hash(value: B256) -> Value {
    Value::String(format!("{value:#x}"))
}

fn uint_topic(value: &BigUint, field: &'static str) -> Result<Value, ChainError> {
    let word = big_to_u256(value, field)?.to_be_bytes::<32>();
    Ok(Value::String(format!("0x{}", hex::encode(word))))
}

fn address_topic(value: Address) -> Value {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(value.as_slice());
    Value::String(format!("0x{}", hex::encode(word)))
}

fn decode_event<E: SolEvent>(log: &RpcLog) -> Result<E, ChainError> {
    let topics = log
        .topics
        .iter()
        .map(|topic| B256::from_str(topic))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| ChainError::EventDecode {
            event: E::SIGNATURE,
            block: log.block_number,
            index: log.log_index,
            message: error.to_string(),
        })?;
    let data = hex::decode(log.data.trim_start_matches("0x")).map_err(|error| {
        ChainError::EventDecode {
            event: E::SIGNATURE,
            block: log.block_number,
            index: log.log_index,
            message: error.to_string(),
        }
    })?;
    E::decode_raw_log_validate(topics, &data).map_err(|error| ChainError::EventDecode {
        event: E::SIGNATURE,
        block: log.block_number,
        index: log.log_index,
        message: error.to_string(),
    })
}

fn merge_log_metrics(left: LogMetrics, right: LogMetrics) -> LogMetrics {
    LogMetrics {
        requests: left.requests.saturating_add(right.requests),
        splits: left.splits.saturating_add(right.splits),
        errors: left.errors.saturating_add(right.errors),
        elapsed_ms: left.elapsed_ms.saturating_add(right.elapsed_ms),
    }
}

pub async fn read_input_events<R: Rpc + ?Sized>(
    rpc: &R,
    defi_insurance: Address,
    incident_id: &BigUint,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(Vec<ClaimEvent>, LogMetrics), ChainError> {
    let registration_filter = LogFilter {
        address: defi_insurance.to_string(),
        topics: vec![
            topic_hash(IDefiInsurance::ClaimRegistered::SIGNATURE_HASH),
            Value::Null,
            uint_topic(incident_id, "incidentId")?,
        ],
    };
    let (registration_logs, registration_metrics) =
        get_logs(rpc, &registration_filter, from_block, to_block, max_range).await?;
    let mut claim_ids = HashSet::with_capacity(registration_logs.len());
    let mut events = Vec::with_capacity(registration_logs.len());
    for log in registration_logs {
        let decoded = decode_event::<IDefiInsurance::ClaimRegistered>(&log)?;
        let claim_id = u256_to_big(decoded.claimId);
        claim_ids.insert(claim_id.clone());
        events.push(ClaimEvent {
            kind: EventKind::Register,
            claim_id,
            user: from_alloy(decoded.user),
            amount: BigUint::from(decoded.insuredTokenAmount),
            score_to_spend: u256_to_big(decoded.scoreToSpend),
            booster_amount: u256_to_big(decoded.boosterAmount),
            block_number: log.block_number,
            log_index: log.log_index,
        });
    }

    // ClaimCancelled has no incidentId topic; read all and retain registered IDs.
    let cancellation_filter = LogFilter {
        address: defi_insurance.to_string(),
        topics: vec![topic_hash(IDefiInsurance::ClaimCancelled::SIGNATURE_HASH)],
    };
    let (cancellation_logs, cancellation_metrics) =
        get_logs(rpc, &cancellation_filter, from_block, to_block, max_range).await?;
    for log in cancellation_logs {
        let decoded = decode_event::<IDefiInsurance::ClaimCancelled>(&log)?;
        let claim_id = u256_to_big(decoded.claimId);
        if claim_ids.contains(&claim_id) {
            events.push(ClaimEvent {
                kind: EventKind::Cancel,
                claim_id,
                user: from_alloy(decoded.user),
                amount: BigUint::from(0u8),
                score_to_spend: BigUint::from(0u8),
                booster_amount: BigUint::from(0u8),
                block_number: log.block_number,
                log_index: log.log_index,
            });
        }
    }
    events.sort_by_key(|event| (event.block_number, event.log_index));
    Ok((
        events,
        merge_log_metrics(registration_metrics, cancellation_metrics),
    ))
}

/// Account filters read together. The transport still bounds requests in flight.
const ACCOUNT_FILTERS_AT_ONCE: usize = 8;
/// When the provider refuses a range of this many blocks, read the balances at each of them
/// instead of looking for the full block inside. dRPC answers about one dense log query per
/// second but thousands of balances, and nobody can slow those down by adding logs.
const BALANCE_READ_RANGE: u64 = 1_000;

/// Most (account, block) pairs whose balances are worked on at once. In the worst case every
/// pair holds a different balance at about 110 bytes. This keeps the whole program near 3 GB
/// however many claims are filed and however often their balances move.
const MAX_PAIRS_IN_MEMORY: usize = 20_000_000;
/// ERC-20 accounts worked on at once: three log filters, which leaves room for slices of
/// 100,000 blocks.
const ACCOUNTS_IN_MEMORY: usize = 3 * ACCOUNTS_PER_READ;

/// What is held: an ERC-20 token, or one id of an ERC-1155 collection.
#[derive(Clone, Copy)]
enum Asset<'a> {
    Erc20(Address),
    Erc1155(Address, &'a BigUint),
}

/// One log query over the transfers of a batch of accounts.
struct TransferQuery {
    filter: LogFilter,
    batch: usize,
    outgoing: bool,
    incoming: bool,
}

impl Asset<'_> {
    fn address(self) -> Address {
        match self {
            Self::Erc20(address) | Self::Erc1155(address, _) => address,
        }
    }

    fn balance_calls(
        self,
        accounts: &BTreeSet<Address>,
    ) -> Result<Vec<IMulticall3::Call3>, ChainError> {
        accounts
            .iter()
            .map(|account| {
                let account = to_alloy(*account);
                Ok(match self {
                    Self::Erc20(token) => read_call(token, IERC20::balanceOfCall { account }),
                    Self::Erc1155(collection, id) => {
                        let id = big_to_u256(id, "ERC1155 id")?;
                        read_call(collection, IERC1155::balanceOfCall { account, id })
                    }
                })
            })
            .collect()
    }

    async fn balances_at<R: Rpc + ?Sized>(
        self,
        rpc: &R,
        accounts: &BTreeSet<Address>,
        block: u64,
    ) -> Result<BTreeMap<Address, BigUint>, ChainError> {
        let reads = aggregate_reads(rpc, self.balance_calls(accounts)?, block).await?;
        let balances = accounts.iter().zip(reads).map(|(account, data)| {
            // Both standards return one uint256.
            let balance = decode_read::<IERC20::balanceOfCall>(&data)?;
            Ok((*account, u256_to_big(balance)))
        });
        balances.collect()
    }

    /// ERC-20 transfers are filtered by account, in batches. The booster check reads every
    /// transfer of the collection once, so its cost does not grow with the number of claims:
    /// per-account queries let a few dozen cheap booster claims exhaust the deadline.
    fn queries(self, batches: &[BTreeSet<Address>]) -> Vec<TransferQuery> {
        let address = self.address().to_string();
        match self {
            Self::Erc20(_) => batches
                .iter()
                .enumerate()
                .flat_map(|(batch, accounts)| {
                    let transfer = topic_hash(IERC20::Transfer::SIGNATURE_HASH);
                    let options =
                        Value::Array(accounts.iter().copied().map(address_topic).collect());
                    let query = |topics, outgoing| TransferQuery {
                        filter: LogFilter {
                            address: address.clone(),
                            topics,
                        },
                        batch,
                        outgoing,
                        incoming: !outgoing,
                    };
                    [
                        query(vec![transfer.clone(), options.clone()], true),
                        query(vec![transfer, Value::Null, options], false),
                    ]
                })
                .collect(),
            Self::Erc1155(..) => batches
                .iter()
                .enumerate()
                .map(|(batch, _)| TransferQuery {
                    filter: LogFilter {
                        address: address.clone(),
                        topics: vec![Value::Array(vec![
                            topic_hash(IERC1155::TransferSingle::SIGNATURE_HASH),
                            topic_hash(IERC1155::TransferBatch::SIGNATURE_HASH),
                        ])],
                    },
                    batch,
                    outgoing: true,
                    incoming: true,
                })
                .collect(),
        }
    }

    fn batches(self, accounts: &BTreeSet<Address>) -> Vec<BTreeSet<Address>> {
        let size = match self {
            Self::Erc20(_) => ACCOUNTS_PER_READ,
            Self::Erc1155(..) => accounts.len().max(1),
        };
        let accounts = accounts.iter().copied().collect::<Vec<_>>();
        accounts
            .chunks(size)
            .map(|batch| batch.iter().copied().collect())
            .collect()
    }

    fn decode(self, log: &RpcLog) -> Result<(Address, Address, BigUint), ChainError> {
        let (from, to, value) = match self {
            Self::Erc20(_) => {
                let event = decode_event::<IERC20::Transfer>(log)?;
                (event.from, event.to, u256_to_big(event.value))
            }
            Self::Erc1155(_, id) => {
                let wanted = big_to_u256(id, "ERC1155 id")?;
                let single = topic_hash(IERC1155::TransferSingle::SIGNATURE_HASH);
                if log.topics.first().map(String::as_str) == single.as_str() {
                    let event = decode_event::<IERC1155::TransferSingle>(log)?;
                    let value = values_for_id(&[event.id], &[event.value], wanted)?;
                    (event.from, event.to, value)
                } else {
                    let event = decode_event::<IERC1155::TransferBatch>(log)?;
                    let value = values_for_id(&event.ids, &event.values, wanted)?;
                    (event.from, event.to, value)
                }
            }
        };
        Ok((from_alloy(from), from_alloy(to), value))
    }
}

/// What one block did to one balance.
enum BlockChange {
    /// Sum of the transfers in the logs.
    Net(BigInt),
    /// The balance itself, read because the provider does not serve this block's logs.
    Balance(BigUint),
}

type AccountChanges = BTreeMap<Address, BTreeMap<u64, BlockChange>>;

/// How balances moved over a range of blocks, checked against the chain at both ends.
pub struct BalanceHistory {
    /// Per account, the balance at the end of every block that changed it, in chain order.
    pub balances: BTreeMap<Address, Vec<(u64, BigUint)>>,
    /// Transfers read from logs.
    pub transfers: usize,
    pub metrics: LogMetrics,
}

/// Whether to repeat a read in small ranges: the replayed history disagrees with chain
/// state, which is what logs silently dropped by the provider look like.
fn should_rescan(error: &ChainError, max_range: u64) -> bool {
    max_range > RESCAN_LOG_RANGE
        && matches!(
            error,
            ChainError::ReplayUnderflow { .. } | ChainError::BalanceReplayMismatch { .. }
        )
}

/// End-of-block balances of the accounts in `start`, which holds their balances at
/// `from_block`, for every block in `from_block + 1..=to_block`.
///
/// Transfer logs show which blocks changed a balance. Anyone can put more logs into a block
/// than a provider will return, so around such a block the balances themselves are read.
/// Only end-of-block balances are used, so the result is the same either way.
async fn balance_history<R: Rpc + ?Sized>(
    rpc: &R,
    asset: Asset<'_>,
    start: &BTreeMap<Address, BigUint>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<BalanceHistory, ChainError> {
    let read = |range| balance_history_once(rpc, asset, start, from_block, to_block, range);
    match read(max_range).await {
        Err(error) if should_rescan(&error, max_range) => read(RESCAN_LOG_RANGE).await,
        result => result,
    }
}

async fn balance_history_once<R: Rpc + ?Sized>(
    rpc: &R,
    asset: Asset<'_>,
    start: &BTreeMap<Address, BigUint>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<BalanceHistory, ChainError> {
    let mut history = BalanceHistory {
        balances: BTreeMap::new(),
        transfers: 0,
        metrics: LogMetrics::default(),
    };
    if to_block <= from_block || start.is_empty() {
        return Ok(history);
    }
    let accounts = start.keys().copied().collect::<BTreeSet<_>>();
    let batches = asset.batches(&accounts);
    let batches = batches.as_slice();
    let mut parts = stream::iter(asset.queries(batches))
        .map(|query| {
            read_changes(
                rpc,
                asset,
                batches,
                query,
                from_block + 1,
                to_block,
                max_range,
            )
        })
        .buffer_unordered(ACCOUNT_FILTERS_AT_ONCE);
    let mut changes = AccountChanges::new();
    let mut unread = vec![BTreeSet::new(); batches.len()];
    while let Some(part) = parts.try_next().await? {
        history.transfers += part.transfers;
        history.metrics = merge_log_metrics(history.metrics, part.metrics);
        unread[part.batch].extend(part.unread);
        for (account, blocks) in part.changes {
            for (block, net) in blocks {
                add_net(&mut changes, account, block, net);
            }
        }
    }
    for (accounts, blocks) in batches.iter().zip(unread) {
        read_unread_blocks(rpc, asset, accounts, blocks, &mut changes).await?;
    }

    let end = asset.balances_at(rpc, &accounts, to_block).await?;
    for (account, balance) in start {
        let mut balance = balance.clone();
        let mut balances = Vec::new();
        for (block, change) in changes.remove(account).unwrap_or_default() {
            let next = match change {
                BlockChange::Balance(balance) => balance,
                BlockChange::Net(net) => (BigInt::from(balance.clone()) + net).to_biguint().ok_or(
                    ChainError::ReplayUnderflow {
                        asset: asset.address(),
                        block,
                    },
                )?,
            };
            if next != balance {
                balances.push((block, next.clone()));
                balance = next;
            }
        }
        let actual = end.get(account).cloned().ok_or_else(|| {
            ChainError::InvalidConfiguration("missing ending account balance".to_owned())
        })?;
        if actual != balance {
            return Err(ChainError::BalanceReplayMismatch {
                asset: asset.address(),
                replayed: balance,
                actual,
                block: to_block,
            });
        }
        history.balances.insert(*account, balances);
    }
    Ok(history)
}

/// Reads the balances of `accounts` at the end of every block in `blocks`, whose logs are
/// missing or incomplete, and puts them in place of what the logs said.
async fn read_unread_blocks<R: Rpc + ?Sized>(
    rpc: &R,
    asset: Asset<'_>,
    accounts: &BTreeSet<Address>,
    blocks: BTreeSet<u64>,
    changes: &mut AccountChanges,
) -> Result<(), ChainError> {
    if blocks.is_empty() {
        return Ok(());
    }
    for account in accounts {
        if let Some(changes) = changes.get_mut(account) {
            changes.retain(|block, _| !blocks.contains(block));
        }
    }
    let plans = &read_plans(asset.balance_calls(accounts)?)?;
    let largest = plans.iter().map(|plan| plan.data.len()).max().unwrap_or(0);
    // Hex doubles the call data; 200 bytes cover the rest of one batch member.
    let per_batch = (MAX_BATCH_BYTES / (2 * largest + 200)).clamp(1, MAX_BATCH_METHODS);
    let blocks = blocks.into_iter().collect::<Vec<_>>();
    let chunks = blocks.chunks(per_batch).map(<[u64]>::to_vec);
    let mut reads = stream::iter(chunks.collect::<Vec<_>>())
        .map(|blocks| async move {
            let reads = aggregate_reads_at_blocks(rpc, plans, &blocks).await?;
            Ok::<_, ChainError>((blocks, reads))
        })
        .buffered(MAX_CONCURRENT_REQUESTS);
    // Keep only what changed since the block before: millions of equal balances would not fit
    // in memory.
    let mut previous = BTreeMap::<Address, (u64, BigUint)>::new();
    while let Some((blocks, reads)) = reads.try_next().await? {
        for (block, reads) in blocks.into_iter().zip(reads) {
            for (account, data) in accounts.iter().zip(reads) {
                let balance = u256_to_big(decode_read::<IERC20::balanceOfCall>(&data)?);
                let before = previous.insert(*account, (block, balance.clone()));
                if before.is_some_and(|(at, before)| at + 1 == block && before == balance) {
                    continue;
                }
                let changes = changes.entry(*account).or_default();
                changes.insert(block, BlockChange::Balance(balance));
            }
        }
    }
    Ok(())
}

fn add_net(changes: &mut AccountChanges, account: Address, block: u64, value: BigInt) {
    let changes = changes.entry(account).or_default();
    match changes
        .entry(block)
        .or_insert(BlockChange::Net(BigInt::ZERO))
    {
        BlockChange::Net(net) => *net += value,
        BlockChange::Balance(_) => {}
    }
}

struct QueryChanges {
    batch: usize,
    changes: BTreeMap<Address, BTreeMap<u64, BigInt>>,
    unread: Vec<u64>,
    transfers: usize,
    metrics: LogMetrics,
}

/// Adds up one query's transfers per block as they arrive, so memory depends on the blocks and
/// accounts involved and not on how many transfers someone puts into them.
async fn read_changes<R: Rpc + ?Sized>(
    rpc: &R,
    asset: Asset<'_>,
    batches: &[BTreeSet<Address>],
    query: TransferQuery,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<QueryChanges, ChainError> {
    let accounts = &batches[query.batch];
    let mut changes = BTreeMap::<Address, BTreeMap<u64, BigInt>>::new();
    let mut unread = Vec::new();
    let mut transfers = 0usize;
    let metrics = read_logs(
        rpc,
        &query.filter,
        from_block,
        to_block,
        max_range,
        BALANCE_READ_RANGE,
        |part| {
            let logs = match part {
                LogPart::Logs(logs) => logs,
                LogPart::Unread(from, to, _) => {
                    unread.extend(from..=to);
                    return Ok(());
                }
            };
            for log in &logs {
                let (from, to, value) = asset.decode(log)?;
                // A transfer between two tracked accounts is returned in both directions.
                transfers += usize::from(
                    query.outgoing || !batches.iter().any(|batch| batch.contains(&from)),
                );
                // Neither changes a balance, and both are cheap to send in large numbers.
                if from == to || value == BigUint::ZERO {
                    continue;
                }
                let value = BigInt::from(value);
                let mut add = |account, value| {
                    let blocks = changes.entry(account).or_default();
                    *blocks.entry(log.block_number).or_default() += value;
                };
                if query.incoming && accounts.contains(&to) {
                    add(to, value.clone());
                }
                if query.outgoing && accounts.contains(&from) {
                    add(from, -value);
                }
            }
            Ok::<_, ChainError>(())
        },
    )
    .await?;
    Ok(QueryChanges {
        batch: query.batch,
        changes,
        unread,
        transfers,
        metrics,
    })
}

/// Calls `visit` with every change in [`BalanceHistory`], in chain order for each account.
/// Works on a limited number of accounts and blocks at a time, each checked against the chain
/// before it is visited, so memory does not grow with the claims or the length of the history.
/// The returned number of transfers is only a statistic: a transfer between accounts of two
/// different groups is counted in both.
async fn visit_balances<R: Rpc + ?Sized, E: From<ChainError>>(
    rpc: &R,
    asset: Asset<'_>,
    start: &BTreeMap<Address, BigUint>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
    mut visit: impl FnMut(Address, u64, BigUint) -> Result<(), E>,
) -> Result<(usize, LogMetrics), E> {
    let mut transfers = 0usize;
    let mut metrics = LogMetrics::default();
    // One booster query covers every account, so only its blocks are divided.
    let at_once = match asset {
        Asset::Erc20(_) => ACCOUNTS_IN_MEMORY,
        Asset::Erc1155(..) => start.len().max(1),
    };
    let everyone = start.iter().collect::<Vec<_>>();
    for group in everyone.chunks(at_once) {
        let mut balances = group
            .iter()
            .map(|(account, balance)| (**account, (*balance).clone()))
            .collect::<BTreeMap<_, _>>();
        let blocks = ((MAX_PAIRS_IN_MEMORY / group.len()) as u64).clamp(1, max_range.max(1));
        let mut from = from_block;
        while from < to_block {
            let to = from.saturating_add(blocks).min(to_block);
            let history = balance_history(rpc, asset, &balances, from, to, max_range).await?;
            transfers = transfers.saturating_add(history.transfers);
            metrics = merge_log_metrics(metrics, history.metrics);
            for (account, changes) in history.balances {
                if let Some((_, last)) = changes.last() {
                    balances.insert(account, last.clone());
                }
                for (block, balance) in changes {
                    visit(account, block, balance)?;
                }
            }
            from = to;
        }
    }
    Ok((transfers, metrics))
}

/// `visit_balances` for an ERC-20 token.
pub async fn visit_erc20_balances<R: Rpc + ?Sized, E: From<ChainError>>(
    rpc: &R,
    token: Address,
    start: &BTreeMap<Address, BigUint>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
    visit: impl FnMut(Address, u64, BigUint) -> Result<(), E>,
) -> Result<(usize, LogMetrics), E> {
    let asset = Asset::Erc20(token);
    visit_balances(rpc, asset, start, from_block, to_block, max_range, visit).await
}

/// End-of-block balances of an ERC-20 token. See [`BalanceHistory`].
pub async fn erc20_balance_history<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    start: &BTreeMap<Address, BigUint>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<BalanceHistory, ChainError> {
    balance_history(
        rpc,
        Asset::Erc20(token),
        start,
        from_block,
        to_block,
        max_range,
    )
    .await
}

/// Lowest balance each account held at the end of any block in `from_block..=to_block`.
async fn minimums_over<R: Rpc + ?Sized>(
    rpc: &R,
    asset: Asset<'_>,
    accounts: &BTreeSet<Address>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(BTreeMap<Address, BigUint>, LogMetrics), ChainError> {
    let start = asset.balances_at(rpc, accounts, from_block).await?;
    let mut minimums = start.clone();
    let lower = |account, _, balance| {
        if let Some(minimum) = minimums.get_mut(&account)
            && balance < *minimum
        {
            *minimum = balance;
        }
        Ok::<_, ChainError>(())
    };
    let (_, metrics) =
        visit_balances(rpc, asset, &start, from_block, to_block, max_range, lower).await?;
    Ok((minimums, metrics))
}

/// Lowest end-of-block balance each account held in `from_block..=to_block`.
pub async fn min_balances_over<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    accounts: &BTreeSet<Address>,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(BTreeMap<Address, BigUint>, LogMetrics), ChainError> {
    minimums_over(
        rpc,
        Asset::Erc20(token),
        accounts,
        from_block,
        to_block,
        max_range,
    )
    .await
}

/// Lowest end-of-block ERC-1155 balance of `id` each account held in `from_block..=to_block`.
pub async fn min_erc1155_balances_over<R: Rpc + ?Sized>(
    rpc: &R,
    collection: Address,
    accounts: &BTreeSet<Address>,
    id: &BigUint,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(BTreeMap<Address, BigUint>, LogMetrics), ChainError> {
    let asset = Asset::Erc1155(collection, id);
    minimums_over(rpc, asset, accounts, from_block, to_block, max_range).await
}

fn values_for_id(ids: &[U256], values: &[U256], wanted: U256) -> Result<BigUint, ChainError> {
    if ids.len() != values.len() {
        return Err(ChainError::BatchLengthMismatch);
    }
    Ok(ids
        .iter()
        .zip(values)
        .filter(|(id, _)| **id == wanted)
        .fold(BigUint::from(0u8), |sum, (_, value)| {
            sum + u256_to_big(*value)
        }))
}

/// Balance multiplied by blocks held, over `from_block..to_block`.
async fn token_block_integral<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    account: Address,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(BigUint, LogMetrics), ChainError> {
    let mut balance = balance_of_at(rpc, token, account, from_block).await?;
    let start = BTreeMap::from([(account, balance.clone())]);
    let mut history =
        erc20_balance_history(rpc, token, &start, from_block, to_block, max_range).await?;
    let mut integral = BigUint::from(0u8);
    let mut cursor = from_block;
    for (block, next) in history.balances.remove(&account).unwrap_or_default() {
        integral += balance * BigUint::from(block - cursor);
        (cursor, balance) = (block, next);
    }
    integral += balance * BigUint::from(to_block - cursor);
    Ok((integral, history.metrics))
}

pub async fn earned_score_of<R: Rpc + ?Sized>(
    rpc: &R,
    scored_tokens: &[ScoredToken],
    account: Address,
    as_of_block: u64,
    max_range: u64,
) -> Result<(BigUint, LogMetrics), ChainError> {
    let mut numerator = BigUint::from(0u8);
    let mut metrics = LogMetrics::default();
    for scored in scored_tokens {
        for (index, point) in scored.rates.iter().enumerate() {
            let next_from = scored
                .rates
                .get(index + 1)
                .map_or(as_of_block, |next| next.from_block);
            let to_block = next_from.min(as_of_block);
            if point.rate == BigUint::from(0u8) || point.from_block >= to_block {
                continue;
            }
            let (integral, segment_metrics) = token_block_integral(
                rpc,
                scored.token,
                account,
                point.from_block,
                to_block,
                max_range,
            )
            .await?;
            metrics = merge_log_metrics(metrics, segment_metrics);
            let normalized = if scored.decimals <= 18 {
                integral * BigUint::from(10u8).pow(u32::from(18 - scored.decimals))
            } else {
                integral / BigUint::from(10u8).pow(u32::from(scored.decimals - 18))
            };
            numerator += normalized * &point.rate;
        }
    }
    Ok((
        numerator / BigUint::from(1_000_000_000_000_000_000u64),
        metrics,
    ))
}

pub async fn twap_ratio_before<R: Rpc + ?Sized>(
    rpc: &R,
    config: &IncidentConfig,
    reference_block: u64,
) -> Result<BigUint, ChainError> {
    let step = config.params.sample_step_blocks;
    if step == 0 {
        return Err(ChainError::InvalidConfiguration(
            "sampleStepBlocks is zero".to_owned(),
        ));
    }
    let start = if reference_block > config.params.twap_lookback_blocks {
        reference_block - config.params.twap_lookback_blocks
    } else {
        1
    };
    let mut sum = BigUint::from(0u8);
    let mut samples = 0u64;
    let mut block = start;
    while block <= reference_block {
        sum += ratio_at(
            rpc,
            config.conversion_address,
            &config.conversion_call_data,
            block,
        )
        .await?;
        samples = samples.checked_add(1).ok_or_else(|| {
            ChainError::InvalidConfiguration("TWAP sample count overflow".to_owned())
        })?;
        let Some(next) = block.checked_add(step) else {
            break;
        };
        block = next;
    }
    if samples == 0 {
        Ok(BigUint::from(0u8))
    } else {
        Ok(sum / BigUint::from(samples))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TokenTransfer {
    pub from: Address,
    pub to: Address,
    pub value: BigUint,
    pub block_number: u64,
    pub log_index: u64,
}

/// Every transfer of a token, for the local full index. Reads complete logs only.
pub async fn erc20_transfers<R: Rpc + ?Sized>(
    rpc: &R,
    token: Address,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(Vec<TokenTransfer>, LogMetrics), ChainError> {
    if to_block < from_block {
        return Ok((Vec::new(), LogMetrics::default()));
    }
    let filter = LogFilter {
        address: token.to_string(),
        topics: vec![topic_hash(IERC20::Transfer::SIGNATURE_HASH)],
    };
    let (logs, metrics) = get_logs(rpc, &filter, from_block, to_block, max_range).await?;
    let mut transfers = Vec::with_capacity(logs.len());
    for log in logs {
        let event = decode_event::<IERC20::Transfer>(&log)?;
        transfers.push(TokenTransfer {
            from: from_alloy(event.from),
            to: from_alloy(event.to),
            value: u256_to_big(event.value),
            block_number: log.block_number,
            log_index: log.log_index,
        });
    }
    transfers.sort_by_key(|transfer| (transfer.block_number, transfer.log_index));
    Ok((transfers, metrics))
}

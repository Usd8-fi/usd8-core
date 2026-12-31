use aws_sdk_dynamodb::types::AttributeValue;
use aws_types::region::Region;
use lambda_http::{Body, Error, Request, Response, service_fn};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use usd8_score_api::pool_history::{POOL_HISTORY_VERSION, PoolHistorySnapshot, pool_histories_at};
use usd8_score_api::{
    CachedInsuranceScoreSnapshot, IncrementalScoreError, ScoreNetwork, UserCheckpoint,
    compute_incremental_score_at,
};
use usd8_settlement::Address;
use usd8_settlement::chain::{
    ChainError, assert_contract_code_at, block_at_or_before_timestamp, block_by_number,
    finalized_block,
};
use usd8_settlement::rpc::{HttpRpc, LimitedRpc, Rpc, RpcError};

const MAX_CHECKPOINT_BYTES: usize = 128 * 1024;
// Account score rows are permanent: writes REMOVE any legacy `expiresAt`, so the
// table TTL only ever deletes short-lived work-budget rows.
/// Many times what a normal score needs. Anyone can fill blocks with transfers to their own
/// account and then ask for its score; this bounds what that costs us at the RPC provider.
const MAX_REQUESTS_PER_SCORE: u64 = 5_000;
const SCORE_LIST_CACHE_SECONDS: u64 = 300;
const MAX_SCORE_LIST_PAGES: usize = 200;
const DAILY_EPOCH_SECONDS: u64 = 24 * 60 * 60;
const REFRESH_COOLDOWN_SECONDS: u64 = 5 * 60;
const LEGACY_SEPOLIA_CHAIN_ID: u64 = 11_155_111;
// The pool-history row is a cache: the table TTL may drop it a week after its last write.
const POOL_HISTORY_ROW_TTL_SECONDS: u64 = 7 * DAILY_EPOCH_SECONDS;
const MAX_POOL_HISTORY_BYTES: usize = 256 * 1024;
// While the finalized head has not reached the new UTC day, yesterday's history is
// served briefly and re-checked instead of being cached until the next midnight.
const POOL_HISTORY_CATCH_UP_MAX_AGE: u64 = 300;
const DEFAULT_SEPOLIA_SCORE_RPC_URL: &str = "https://rpc.sepolia.ethpandaops.io";

fn completed_utc_epoch(finalized_timestamp: u64) -> Option<u64> {
    let epoch = finalized_timestamp / DAILY_EPOCH_SECONDS * DAILY_EPOCH_SECONDS;
    (epoch >= DAILY_EPOCH_SECONDS).then_some(epoch)
}

fn daily_cache_max_age(epoch: u64, now: u64) -> u64 {
    epoch
        .saturating_add(DAILY_EPOCH_SECONDS)
        .saturating_sub(now)
}

fn is_current_daily_snapshot(
    snapshot_epoch: Option<u64>,
    snapshot_version: u32,
    epoch: u64,
) -> bool {
    snapshot_epoch == Some(epoch) && snapshot_version == usd8_score_api::SCORE_SNAPSHOT_VERSION
}

fn refresh_requested(query: Option<&str>) -> bool {
    query.is_some_and(|query| query.split('&').any(|parameter| parameter == "refresh=1"))
}

fn refresh_throttled(last_refresh_at: Option<u64>, now: u64) -> bool {
    last_refresh_at
        .is_some_and(|timestamp| now < timestamp.saturating_add(REFRESH_COOLDOWN_SECONDS))
}

struct StoredCheckpoint {
    checkpoint: UserCheckpoint,
    snapshot: Option<CachedInsuranceScoreSnapshot>,
    snapshot_epoch: Option<u64>,
    last_refresh_at: Option<u64>,
    version: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedCheckpoint {
    checkpoint: UserCheckpoint,
    snapshot: Option<CachedInsuranceScoreSnapshot>,
    snapshot_epoch: Option<u64>,
}

fn decode_checkpoint_payload(
    payload: &str,
) -> Result<
    (
        UserCheckpoint,
        Option<CachedInsuranceScoreSnapshot>,
        Option<u64>,
    ),
    serde_json::Error,
> {
    if let Ok(persisted) = serde_json::from_str::<PersistedCheckpoint>(payload) {
        return Ok((
            persisted.checkpoint,
            persisted.snapshot,
            persisted.snapshot_epoch,
        ));
    }
    let value: serde_json::Value = serde_json::from_str(payload)?;
    if let Some(checkpoint) = value.get("checkpoint") {
        return Ok((serde_json::from_value(checkpoint.clone())?, None, None));
    }
    Ok((serde_json::from_value(value)?, None, None))
}

struct CalculatedScore {
    value: serde_json::Value,
    cache_max_age: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ScoreNetworkConfig {
    chain_id: u64,
    name: String,
    registry: String,
    rpc_url: String,
    /// Optional paid endpoint. Scores use it first; pool history only after `rpc_url` fails.
    #[serde(default)]
    fallback_rpc_url: Option<String>,
}

struct RuntimeNetwork {
    score: ScoreNetwork,
    registry: Address,
    rpc: HttpRpc,
    fallback_rpc: Option<HttpRpc>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkPolicy {
    calculation_timeout_ms: u64,
    lease_seconds: u64,
    failure_cooldown_seconds: u64,
    budget_window_seconds: u64,
    budget_max_attempts: u64,
    /// Share of the calculation deadline kept for the free RPC when a paid one is configured.
    #[serde(default = "default_primary_rpc_timeout_ms")]
    primary_rpc_timeout_ms: u64,
}
fn default_primary_rpc_timeout_ms() -> u64 {
    8_000
}
impl WorkPolicy {
    /// How long a score may take on the paid RPC before the free one gets the rest.
    fn paid_rpc_timeout(&self) -> std::time::Duration {
        let total = self.calculation_timeout_ms;
        std::time::Duration::from_millis(
            total
                .saturating_sub(self.primary_rpc_timeout_ms)
                .max(total / 2),
        )
    }

    fn from_json(raw: Option<&str>) -> Result<Self, Error> {
        let policy: Self = match raw {
            Some(raw) => serde_json::from_str(raw)?,
            None => Self::default(),
        };
        if !(1..=25_000).contains(&policy.calculation_timeout_ms)
            || !(1..=300).contains(&policy.lease_seconds)
            || policy.lease_seconds < policy.calculation_timeout_ms.div_ceil(1000) + 5
            || !(1..=3600).contains(&policy.failure_cooldown_seconds)
            || !(policy.lease_seconds..=86_400).contains(&policy.budget_window_seconds)
            || !(1..=1000).contains(&policy.budget_max_attempts)
            || !(1..=25_000).contains(&policy.primary_rpc_timeout_ms)
        {
            return Err("invalid USD8_SCORE_WORK_POLICY_JSON bounds".into());
        }
        Ok(policy)
    }
}
impl Default for WorkPolicy {
    fn default() -> Self {
        Self {
            calculation_timeout_ms: 20_000,
            lease_seconds: 30,
            failure_cooldown_seconds: 30,
            budget_window_seconds: 60,
            budget_max_attempts: 10,
            primary_rpc_timeout_ms: default_primary_rpc_timeout_ms(),
        }
    }
}

struct App {
    dynamodb: aws_sdk_dynamodb::Client,
    table: String,
    work_policy: WorkPolicy,
    networks: BTreeMap<u64, RuntimeNetwork>,
    allowed_origin: String,
}

fn required(name: &str) -> Result<String, Error> {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing required environment variable: {name}").into())
}

fn network_configs_from_json(raw: &str) -> Result<BTreeMap<u64, ScoreNetworkConfig>, Error> {
    let configs: Vec<ScoreNetworkConfig> = serde_json::from_str(raw)?;
    if configs.is_empty() {
        return Err("USD8_SCORE_NETWORKS_JSON must configure at least one network".into());
    }
    let mut by_chain_id = BTreeMap::new();
    for config in configs {
        if config.chain_id == 0
            || config.name.trim().is_empty()
            || config.rpc_url.trim().is_empty()
            || config
                .fallback_rpc_url
                .as_deref()
                .is_some_and(|url| url.trim().is_empty())
            || Address::from_str(&config.registry).is_err()
        {
            return Err("USD8_SCORE_NETWORKS_JSON contains an invalid network profile".into());
        }
        if by_chain_id.insert(config.chain_id, config).is_some() {
            return Err("USD8_SCORE_NETWORKS_JSON contains a duplicate chain ID".into());
        }
    }
    Ok(by_chain_id)
}

fn configured_networks(
    network_json: Option<&str>,
    legacy_registry: Option<&str>,
    legacy_rpc_url: Option<&str>,
) -> Result<BTreeMap<u64, ScoreNetworkConfig>, Error> {
    if let Some(network_json) = network_json.filter(|value| !value.is_empty()) {
        return network_configs_from_json(network_json);
    }
    let registry = legacy_registry
        .filter(|value| !value.is_empty())
        .ok_or_else(|| -> Error {
            "missing required environment variable: USD8_SCORE_NETWORKS_JSON or USD8_REGISTRY"
                .into()
        })?;
    let rpc_url = legacy_rpc_url
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_SEPOLIA_SCORE_RPC_URL);
    Ok(BTreeMap::from([(
        LEGACY_SEPOLIA_CHAIN_ID,
        ScoreNetworkConfig {
            chain_id: LEGACY_SEPOLIA_CHAIN_ID,
            name: "Sepolia".to_owned(),
            registry: registry.to_owned(),
            rpc_url: rpc_url.to_owned(),
            fallback_rpc_url: None,
        },
    )]))
}

/// The primary RPC never carries a key. The fallback gets the dRPC key (if any);
/// `HttpRpc::new` refuses to send that key to anything but a trusted dRPC host.
fn runtime_networks_from_configs(
    configs: BTreeMap<u64, ScoreNetworkConfig>,
    fallback_drpc_key: Option<&str>,
) -> Result<BTreeMap<u64, RuntimeNetwork>, Error> {
    configs
        .into_values()
        .map(|config| {
            let registry = Address::from_str(&config.registry)
                .map_err(|()| "USD8_SCORE_NETWORKS_JSON has an invalid Registry address")?;
            let fallback_rpc = config
                .fallback_rpc_url
                .as_deref()
                .map(|url| HttpRpc::new(url, fallback_drpc_key, 10_000))
                .transpose()?;
            Ok((
                config.chain_id,
                RuntimeNetwork {
                    score: ScoreNetwork {
                        chain_id: config.chain_id,
                        name: config.name,
                    },
                    registry,
                    rpc: HttpRpc::new(&config.rpc_url, None, 10_000)?,
                    fallback_rpc,
                },
            ))
        })
        .collect()
}

/// Optional dRPC key for fallback RPCs, read once from an SSM SecureString.
/// The value is never logged; read failures map to a fixed, key-free message.
async fn fallback_drpc_key(sdk: &aws_types::SdkConfig) -> Result<Option<String>, Error> {
    let Some(name) = env::var("USD8_SCORE_FALLBACK_DRPC_KEY_PARAMETER")
        .ok()
        .filter(|name| !name.is_empty())
    else {
        return Ok(None);
    };
    let output = aws_sdk_ssm::Client::new(sdk)
        .get_parameter()
        .name(name)
        .with_decryption(true)
        .send()
        .await
        .map_err(|_| "failed to read USD8_SCORE_FALLBACK_DRPC_KEY_PARAMETER")?;
    let key = output
        .parameter()
        .and_then(|parameter| parameter.value())
        .filter(|key| !key.is_empty())
        .ok_or("USD8_SCORE_FALLBACK_DRPC_KEY_PARAMETER is empty")?;
    Ok(Some(key.to_owned()))
}

fn runtime_networks(
    fallback_drpc_key: Option<&str>,
) -> Result<BTreeMap<u64, RuntimeNetwork>, Error> {
    let network_json = env::var("USD8_SCORE_NETWORKS_JSON").ok();
    let legacy_registry = env::var("USD8_REGISTRY").ok();
    let legacy_rpc_url = env::var("USD8_SCORE_RPC_URL").ok();
    runtime_networks_from_configs(
        configured_networks(
            network_json.as_deref(),
            legacy_registry.as_deref(),
            legacy_rpc_url.as_deref(),
        )?,
        fallback_drpc_key,
    )
}

enum ScoreRequest {
    Explicit { chain_id: u64, account: Address },
    Legacy { account: Address },
}

fn score_request_from_path(path: &str) -> Option<Result<ScoreRequest, ()>> {
    let mut segments = path.strip_prefix("/score/")?.split('/');
    let first = segments.next()?;
    let second = segments.next();
    if segments.next().is_some() {
        return None;
    }
    Some(match second {
        None => Address::from_str(first).map(|account| ScoreRequest::Legacy { account }),
        Some(account) => match (first.parse::<u64>(), Address::from_str(account)) {
            (Ok(chain_id), Ok(account)) if chain_id != 0 => {
                Ok(ScoreRequest::Explicit { chain_id, account })
            }
            _ => Err(()),
        },
    })
}

/// `GET /scores` (single configured network) or `GET /scores/{chainId}`.
enum ScoreListRequest {
    Explicit { chain_id: u64 },
    Legacy,
}

fn score_list_request_from_path(path: &str) -> Option<Result<ScoreListRequest, ()>> {
    let rest = path.strip_prefix("/scores")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() {
        return Some(Ok(ScoreListRequest::Legacy));
    }
    let chain = rest.strip_prefix('/')?;
    if chain.contains('/') {
        return None;
    }
    Some(match chain.parse::<u64>() {
        Ok(chain_id) if chain_id != 0 => Ok(ScoreListRequest::Explicit { chain_id }),
        _ => Err(()),
    })
}

/// `GET /pools/{chainId}`: the daily cover-pool reward history behind the site's APY.
fn pool_history_request_from_path(path: &str) -> Option<Result<u64, ()>> {
    let rest = path.strip_prefix("/pools/")?;
    let chain = rest.strip_suffix('/').unwrap_or(rest);
    if chain.contains('/') {
        return None;
    }
    Some(match chain.parse::<u64>() {
        Ok(chain_id) if chain_id != 0 => Ok(chain_id),
        _ => Err(()),
    })
}

fn pool_history_key(chain_id: u64, registry: Address) -> String {
    format!("pool-history#{chain_id}#{registry}")
}

/// One stored account row, as last saved. Never recalculated by the list route.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ListedScore {
    account: String,
    gross_earned_score: String,
    available_score: String,
    score_spent: String,
    reference_block: String,
    snapshot_timestamp: String,
    last_refresh_at: Option<u64>,
}

/// Decimal-string comparison for non-negative integers of any length.
fn compare_decimal(left: &str, right: &str) -> std::cmp::Ordering {
    let left = left.trim_start_matches('0');
    let right = right.trim_start_matches('0');
    left.len().cmp(&right.len()).then_with(|| left.cmp(right))
}

/// Highest total score first; ties by account for a stable order.
fn sort_listed_scores(rows: &mut [ListedScore]) {
    rows.sort_by(|a, b| {
        compare_decimal(&b.gross_earned_score, &a.gross_earned_score)
            .then_with(|| a.account.cmp(&b.account))
    });
}

fn listed_score_from_item(
    item: &std::collections::HashMap<String, AttributeValue>,
) -> Option<ListedScore> {
    let payload = item.get("payload")?.as_s().ok()?;
    if payload.len() > MAX_CHECKPOINT_BYTES {
        return None;
    }
    let (_, snapshot, _) = decode_checkpoint_payload(payload).ok()?;
    let snapshot = snapshot?;
    Some(ListedScore {
        account: snapshot.account,
        gross_earned_score: snapshot.gross_earned_score,
        available_score: snapshot.available_score,
        score_spent: snapshot.score_spent,
        reference_block: snapshot.reference_block,
        snapshot_timestamp: snapshot.snapshot_timestamp,
        last_refresh_at: item
            .get("lastRefreshAt")
            .and_then(|value| value.as_n().ok())
            .and_then(|value| value.parse().ok()),
    })
}

/// Chain served by the chain-less legacy routes (`/score/{account}`, `/scores`):
/// the only configured network, or Sepolia when several are configured, because
/// the legacy routes predate multi-network support and only ever meant Sepolia.
/// Every other network must be addressed explicitly.
fn legacy_chain_id(networks: &BTreeMap<u64, RuntimeNetwork>) -> Option<u64> {
    match networks.len() {
        1 => networks.keys().next().copied(),
        _ => networks
            .contains_key(&LEGACY_SEPOLIA_CHAIN_ID)
            .then_some(LEGACY_SEPOLIA_CHAIN_ID),
    }
}

/// Whether the Registry had bytecode at `block`. Missing code is an answer, not an error;
/// every other RPC failure still propagates.
async fn registry_existed_at<R: Rpc + ?Sized>(
    rpc: &R,
    registry: Address,
    block: u64,
) -> Result<bool, ChainError> {
    match assert_contract_code_at(rpc, &registry.to_string(), "Registry", block).await {
        Ok(()) => Ok(true),
        Err(ChainError::MissingCode { .. }) => Ok(false),
        Err(error) => Err(error),
    }
}

fn checkpoint_key(chain_id: u64, registry: Address, account: Address) -> String {
    format!("{chain_id}#{registry}#{account}")
}

#[derive(Debug)]
struct Lease {
    generation: u64,
}

impl App {
    // Shared by every chain/Registry/account in this table, not a process-local limiter.
    // Tokens are never refunded: failed attempts also consume the work budget.
    async fn reserve_budget(&self, now: u64) -> Result<bool, Error> {
        let request = self
            .dynamodb
            .update_item()
            .table_name(&self.table)
            .key(
                "pk",
                AttributeValue::S(format!(
                    "work-budget#{}",
                    now / self.work_policy.budget_window_seconds
                )),
            )
            .update_expression("SET expiresAt = :ttl ADD used :one")
            .condition_expression("attribute_not_exists(used) OR used < :limit")
            .expression_attribute_values(
                ":ttl",
                AttributeValue::N((now + DAILY_EPOCH_SECONDS).to_string()),
            )
            .expression_attribute_values(":one", AttributeValue::N("1".into()))
            .expression_attribute_values(
                ":limit",
                AttributeValue::N(self.work_policy.budget_max_attempts.to_string()),
            );
        match request.send().await {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn acquire(
        &self,
        key: &str,
        epoch: u64,
        expected: Option<u64>,
        now: u64,
    ) -> Result<Option<Lease>, Error> {
        use aws_sdk_dynamodb::types::ReturnValue;
        let version_condition = if expected.is_some() {
            "#v = :expected"
        } else {
            "attribute_not_exists(#v)"
        };
        let mut request = self.dynamodb.update_item().table_name(&self.table)
            .key("pk", AttributeValue::S(key.to_owned()))
            .update_expression("SET leaseUntil = :until, retryAfter = :retry, attemptedAt = :now, snapshotGeneration = :epoch REMOVE expiresAt ADD generation :one")
            .condition_expression(format!("(attribute_not_exists(leaseUntil) OR leaseUntil <= :now) AND (attribute_not_exists(retryAfter) OR retryAfter <= :now) AND ({version_condition})"))
            .expression_attribute_names("#v", "version")
            .expression_attribute_values(":until", AttributeValue::N((now + self.work_policy.lease_seconds).to_string()))
            .expression_attribute_values(":retry", AttributeValue::N((now + self.work_policy.lease_seconds + self.work_policy.failure_cooldown_seconds).to_string()))
            .expression_attribute_values(":now", AttributeValue::N(now.to_string()))
            .expression_attribute_values(":epoch", AttributeValue::N(epoch.to_string()))
            .expression_attribute_values(":one", AttributeValue::N("1".into()))
            .return_values(ReturnValue::AllNew);
        if let Some(expected) = expected {
            request = request
                .expression_attribute_values(":expected", AttributeValue::N(expected.to_string()));
        }
        match request.send().await {
            Ok(output) => Ok(Some(Lease {
                generation: output
                    .attributes
                    .as_ref()
                    .and_then(|attrs| attrs.get("generation"))
                    .and_then(|v| v.as_n().ok())
                    .ok_or("lease generation missing")?
                    .parse()?,
            })),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Every saved account row for this chain and Registry, exactly as stored.
    /// Read-only: no RPC, no lease, no work budget.
    async fn list_scores(&self, network: &RuntimeNetwork) -> Result<Vec<ListedScore>, Error> {
        let prefix = format!("{}#{}#", network.score.chain_id, network.registry);
        let mut rows = Vec::new();
        let mut start_key = None;
        for _ in 0..MAX_SCORE_LIST_PAGES {
            let output = self
                .dynamodb
                .scan()
                .table_name(&self.table)
                .filter_expression("begins_with(pk, :prefix)")
                .projection_expression("pk, payload, lastRefreshAt")
                .expression_attribute_values(":prefix", AttributeValue::S(prefix.clone()))
                .set_exclusive_start_key(start_key)
                .send()
                .await?;
            rows.extend(output.items().iter().filter_map(listed_score_from_item));
            start_key = output.last_evaluated_key;
            if start_key.is_none() {
                sort_listed_scores(&mut rows);
                return Ok(rows);
            }
        }
        Err("score list exceeds the page limit".into())
    }

    async fn load(
        &self,
        network: &RuntimeNetwork,
        account: Address,
    ) -> Result<Option<StoredCheckpoint>, Error> {
        let output = self
            .dynamodb
            .get_item()
            .table_name(&self.table)
            .key(
                "pk",
                AttributeValue::S(checkpoint_key(
                    network.score.chain_id,
                    network.registry,
                    account,
                )),
            )
            .consistent_read(true)
            .send()
            .await?;
        let Some(item) = output.item else {
            return Ok(None);
        };
        // Admission creates metadata-only rows before a first successful replay.
        let Some(payload_value) = item.get("payload") else {
            return Ok(None);
        };
        let payload = payload_value
            .as_s()
            .map_err(|_| "invalid checkpoint payload")?;
        if payload.len() > MAX_CHECKPOINT_BYTES {
            return Err("checkpoint payload exceeds size limit".into());
        }
        let version = item
            .get("version")
            .and_then(|value| value.as_n().ok())
            .ok_or("checkpoint version missing")?
            .parse::<u64>()?;
        let last_refresh_at = item
            .get("lastRefreshAt")
            .and_then(|value| value.as_n().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let (checkpoint, snapshot, snapshot_epoch) = decode_checkpoint_payload(payload)?;
        Ok(Some(StoredCheckpoint {
            checkpoint,
            snapshot,
            snapshot_epoch,
            last_refresh_at,
            version,
        }))
    }

    // Keep checkpoint payload and optimistic-concurrency metadata explicit at this persistence boundary.
    #[allow(clippy::too_many_arguments)]
    async fn save(
        &self,
        network: &RuntimeNetwork,
        account: Address,
        checkpoint: &UserCheckpoint,
        snapshot: &CachedInsuranceScoreSnapshot,
        snapshot_epoch: u64,
        cursor_block: u64,
        expected_version: Option<u64>,
        last_refresh_at: Option<u64>,
        lease: &Lease,
    ) -> Result<bool, Error> {
        let payload = serde_json::to_string(&PersistedCheckpoint {
            checkpoint: checkpoint.clone(),
            snapshot: Some(snapshot.clone()),
            snapshot_epoch: Some(snapshot_epoch),
        })?;
        if payload.len() > MAX_CHECKPOINT_BYTES {
            return Err("checkpoint payload exceeds size limit".into());
        }
        let next_version = expected_version
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("checkpoint version overflow")?;
        // Expiry uses save-construction time, not the server's commit-time clock.
        // A delayed pre-expiry write may complete late, but cannot supersede a newer generation/version.
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let version_condition = if expected_version.is_some() {
            "#version = :expected"
        } else {
            "attribute_not_exists(#version)"
        };
        let mut update = "SET payload = :payload, #version = :version, cursorBlock = :cursor, snapshotEpoch = :epoch, leaseUntil = :zero, retryAfter = :zero".to_owned();
        if last_refresh_at.is_some() {
            update.push_str(", lastRefreshAt = :refresh");
        }
        update.push_str(" REMOVE expiresAt");
        let mut request = self.dynamodb.update_item().table_name(&self.table)
            .key("pk", AttributeValue::S(checkpoint_key(network.score.chain_id, network.registry, account)))
            .update_expression(update)
            .condition_expression(format!("generation = :generation AND leaseUntil > :now AND snapshotGeneration = :epoch AND ({version_condition})"))
            .expression_attribute_names("#version", "version")
            .expression_attribute_values(":payload", AttributeValue::S(payload))
            .expression_attribute_values(":version", AttributeValue::N(next_version.to_string()))
            .expression_attribute_values(":cursor", AttributeValue::N(cursor_block.to_string()))
            .expression_attribute_values(":epoch", AttributeValue::N(snapshot_epoch.to_string()))
            .expression_attribute_values(":zero", AttributeValue::N("0".into()))
            .expression_attribute_values(":generation", AttributeValue::N(lease.generation.to_string()))
            .expression_attribute_values(":now", AttributeValue::N(now.to_string()));
        if let Some(version) = expected_version {
            request = request
                .expression_attribute_values(":expected", AttributeValue::N(version.to_string()));
        }
        if let Some(refresh) = last_refresh_at {
            request = request
                .expression_attribute_values(":refresh", AttributeValue::N(refresh.to_string()));
        }
        match request.send().await {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_conditional_check_failed_exception()) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl App {
    async fn load_pool_history(&self, key: &str) -> Result<Option<PoolHistorySnapshot>, Error> {
        let output = self
            .dynamodb
            .get_item()
            .table_name(&self.table)
            .key("pk", AttributeValue::S(key.to_owned()))
            .consistent_read(true)
            .send()
            .await?;
        let Some(payload) = output
            .item
            .as_ref()
            .and_then(|item| item.get("payload"))
            .and_then(|value| value.as_s().ok())
        else {
            return Ok(None);
        };
        if payload.len() > MAX_POOL_HISTORY_BYTES {
            return Err("pool history payload exceeds size limit".into());
        }
        // A row from an older response shape is a miss, not an error.
        Ok(serde_json::from_str::<PoolHistorySnapshot>(payload)
            .ok()
            .filter(|snapshot| snapshot.version == POOL_HISTORY_VERSION))
    }

    /// One computation at a time per chain; losers serve the stored copy.
    async fn acquire_pool_history_lease(&self, key: &str, now: u64) -> Result<bool, Error> {
        let request = self
            .dynamodb
            .update_item()
            .table_name(&self.table)
            .key("pk", AttributeValue::S(key.to_owned()))
            .update_expression("SET leaseUntil = :until, expiresAt = :ttl")
            .condition_expression("attribute_not_exists(leaseUntil) OR leaseUntil <= :now")
            .expression_attribute_values(
                ":until",
                AttributeValue::N((now + self.work_policy.lease_seconds).to_string()),
            )
            .expression_attribute_values(
                ":ttl",
                AttributeValue::N((now + POOL_HISTORY_ROW_TTL_SECONDS).to_string()),
            )
            .expression_attribute_values(":now", AttributeValue::N(now.to_string()));
        match request.send().await {
            Ok(_) => Ok(true),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn save_pool_history(
        &self,
        key: &str,
        snapshot: &PoolHistorySnapshot,
    ) -> Result<(), Error> {
        let payload = serde_json::to_string(snapshot)?;
        if payload.len() > MAX_POOL_HISTORY_BYTES {
            return Err("pool history payload exceeds size limit".into());
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        self.dynamodb
            .update_item()
            .table_name(&self.table)
            .key("pk", AttributeValue::S(key.to_owned()))
            .update_expression(
                "SET payload = :payload, snapshotEpoch = :epoch, leaseUntil = :zero, expiresAt = :ttl",
            )
            .expression_attribute_values(":payload", AttributeValue::S(payload))
            .expression_attribute_values(":epoch", AttributeValue::N(snapshot.epoch.clone()))
            .expression_attribute_values(":zero", AttributeValue::N("0".into()))
            .expression_attribute_values(
                ":ttl",
                AttributeValue::N((now + POOL_HISTORY_ROW_TTL_SECONDS).to_string()),
            )
            .send()
            .await?;
        Ok(())
    }
}

/// The pool history as of the last block of the previous UTC day, or of the day before
/// while the finalized head has not reached today yet.
async fn compute_pool_history_with_rpc(
    rpc: &HttpRpc,
    network: &RuntimeNetwork,
    epoch: u64,
) -> Result<PoolHistorySnapshot, Error> {
    let finalized = finalized_block(rpc).await?;
    let target_epoch = if finalized.timestamp >= epoch {
        epoch
    } else {
        epoch.saturating_sub(DAILY_EPOCH_SECONDS)
    };
    let reference_number =
        block_at_or_before_timestamp(rpc, target_epoch.saturating_sub(1), finalized.number).await?;
    let reference = block_by_number(rpc, reference_number).await?;
    Ok(pool_histories_at(
        rpc,
        network.score.chain_id,
        network.registry,
        &reference,
        target_epoch,
    )
    .await?)
}

fn pool_history_max_age(snapshot: &PoolHistorySnapshot, epoch: u64, now: u64) -> u64 {
    if snapshot.epoch == epoch.to_string() {
        daily_cache_max_age(epoch, now)
    } else {
        POOL_HISTORY_CATCH_UP_MAX_AGE
    }
}

fn served(mut snapshot: PoolHistorySnapshot, status: &str) -> PoolHistorySnapshot {
    snapshot.cache_status = status.to_owned();
    snapshot.log_requests = "0".to_owned();
    snapshot
}

/// Daily: the first request of a UTC day computes (free RPC first, paid fallback after);
/// every later request that day is one DynamoDB read. Failures serve the last good copy.
async fn pool_history(
    app: &App,
    network: &RuntimeNetwork,
) -> Result<(PoolHistorySnapshot, u64), Error> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let epoch = completed_utc_epoch(now).ok_or("clock predates first UTC day")?;
    let key = pool_history_key(network.score.chain_id, network.registry);
    let stored = app.load_pool_history(&key).await?;
    if let Some(snapshot) = stored.clone().filter(|s| s.epoch == epoch.to_string()) {
        return Ok((
            served(snapshot, "daily-hit"),
            daily_cache_max_age(epoch, now),
        ));
    }
    let stale = |status: &str| -> Result<(PoolHistorySnapshot, u64), Error> {
        stored
            .clone()
            .map(|snapshot| (served(snapshot, status), 0))
            .ok_or_else(|| "pool history unavailable; retry later".into())
    };
    if !app.acquire_pool_history_lease(&key, now).await? {
        return stale("updating");
    }
    if !app.reserve_budget(now).await? {
        return stale("work-throttled");
    }
    let computed = tokio::time::timeout(
        std::time::Duration::from_millis(app.work_policy.calculation_timeout_ms),
        async {
            let primary_ms = app
                .work_policy
                .primary_rpc_timeout_ms
                .min(app.work_policy.calculation_timeout_ms);
            let primary = tokio::time::timeout(
                std::time::Duration::from_millis(primary_ms),
                compute_pool_history_with_rpc(&network.rpc, network, epoch),
            )
            .await
            .unwrap_or_else(|_| Err("primary RPC deadline exceeded".into()));
            match (primary, network.fallback_rpc.as_ref()) {
                (Ok(snapshot), _) => Ok((snapshot, "primary")),
                (Err(primary_error), Some(fallback)) => {
                    eprintln!(
                        "pool history rpc fallback for chain {}: primary failed: {primary_error}",
                        network.score.chain_id,
                    );
                    compute_pool_history_with_rpc(fallback, network, epoch)
                        .await
                        .map(|snapshot| (snapshot, "fallback"))
                }
                (Err(primary_error), None) => Err(primary_error),
            }
        },
    )
    .await
    .unwrap_or_else(|_| Err("pool history deadline exceeded".into()));
    match computed {
        Ok((snapshot, source)) => {
            eprintln!(
                "pool history computed via {source} rpc for chain {}: epoch={} logRequests={}",
                network.score.chain_id, snapshot.epoch, snapshot.log_requests,
            );
            app.save_pool_history(&key, &snapshot).await?;
            let max_age = pool_history_max_age(&snapshot, epoch, now);
            Ok((snapshot, max_age))
        }
        Err(error) => {
            eprintln!(
                "pool history failed for chain {}: {error}",
                network.score.chain_id
            );
            stale("stale")
        }
    }
}

fn response(
    status: u16,
    value: &impl serde::Serialize,
    origin: &str,
    cache_max_age: Option<u64>,
) -> Result<Response<Body>, Error> {
    let cache_control = cache_max_age.map_or_else(
        || "no-store".to_owned(),
        |seconds| format!("public, max-age={seconds}, s-maxage={seconds}"),
    );
    let mut builder = Response::builder().status(status);
    if status == 503 {
        builder = builder.header("retry-after", "60");
    }
    Ok(builder
        .header("content-type", "application/json")
        .header("access-control-allow-origin", origin)
        .header("vary", "origin")
        .header("cache-control", cache_control)
        .body(Body::Text(serde_json::to_string(value)?))?)
}

fn stale_checkpoint(error: &IncrementalScoreError) -> bool {
    matches!(
        error,
        IncrementalScoreError::Malformed(_)
            | IncrementalScoreError::TokenMismatch
            | IncrementalScoreError::DecimalsMismatch
            | IncrementalScoreError::RateHistoryMismatch
            | IncrementalScoreError::RetroactiveRate
            | IncrementalScoreError::CursorRollback
            | IncrementalScoreError::CheckpointIdentity
            | IncrementalScoreError::CheckpointBlockHash
            | IncrementalScoreError::Chain(
                ChainError::ReplayUnderflow { .. } | ChainError::BalanceReplayMismatch { .. }
            )
    )
}

fn unavailable_checkpoint_history(error: &IncrementalScoreError) -> bool {
    matches!(
        error,
        IncrementalScoreError::Chain(ChainError::Rpc(RpcError::JsonRpc { code: -32_000, message }))
            if message.to_ascii_lowercase().contains("historical state")
                && message.to_ascii_lowercase().contains("not available")
    )
}

fn deferred_score(
    stored: Option<&StoredCheckpoint>,
    status: &str,
) -> Result<CalculatedScore, Error> {
    if let Some(mut snapshot) = stored
        .and_then(|stored| stored.snapshot.clone())
        .filter(|snapshot| snapshot.snapshot_version == usd8_score_api::SCORE_SNAPSHOT_VERSION)
    {
        snapshot.cache_status = status.to_owned();
        snapshot.log_requests = "0".to_owned();
        return Ok(CalculatedScore {
            value: serde_json::to_value(snapshot)?,
            cache_max_age: 0,
        });
    }
    Err("score work deferred; retry later".into())
}

/// All chain reads for one score update, against a single RPC. `Ok(None)` means the
/// finalized head has not reached the current UTC day yet (serve the stored snapshot).
async fn compute_with_rpc(
    rpc: &HttpRpc,
    network: &RuntimeNetwork,
    account: Address,
    epoch: u64,
    force_refresh: bool,
    stored: Option<&StoredCheckpoint>,
) -> Result<Option<(CachedInsuranceScoreSnapshot, UserCheckpoint)>, Error> {
    let rpc = &LimitedRpc::new(rpc, MAX_REQUESTS_PER_SCORE);
    let finalized = finalized_block(rpc).await?;
    if completed_utc_epoch(finalized.timestamp) != Some(epoch) {
        return Ok(None);
    }
    let reference = if force_refresh {
        finalized.clone()
    } else {
        let reference_number =
            block_at_or_before_timestamp(rpc, epoch.saturating_sub(1), finalized.number).await?;
        if registry_existed_at(rpc, network.registry, reference_number).await? {
            block_by_number(rpc, reference_number).await?
        } else {
            // Deployment day: the Registry did not exist when the previous UTC day ended, so
            // there is no daily anchor yet. Score at the finalized block until one exists.
            finalized.clone()
        }
    };
    let previous = stored.map(|value| value.checkpoint.clone());
    let computed = compute_incremental_score_at(
        rpc,
        &network.score,
        network.registry,
        account,
        reference.clone(),
        previous,
    )
    .await;
    match computed {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if stored.is_some()
                && (stale_checkpoint(&error) || unavailable_checkpoint_history(&error)) =>
        {
            eprintln!(
                "discarding unavailable score checkpoint for chain {} account {account}: {error}",
                network.score.chain_id,
            );
            Ok(Some(
                compute_incremental_score_at(
                    rpc,
                    &network.score,
                    network.registry,
                    account,
                    reference,
                    None,
                )
                .await?,
            ))
        }
        Err(error) => Err(error.into()),
    }
}

/// The answer from `paid`, or from `free` if `paid` fails or takes longer than `limit`.
async fn paid_then_free<T>(
    limit: std::time::Duration,
    paid: impl Future<Output = Result<T, Error>>,
    free: impl Future<Output = Result<T, Error>>,
) -> Result<(T, &'static str), Error> {
    let error = match tokio::time::timeout(limit, paid).await {
        Ok(Ok(value)) => return Ok((value, "paid")),
        Ok(Err(error)) => error,
        Err(_) => "deadline exceeded".into(),
    };
    eprintln!("score paid RPC failed, trying the free one: {error}");
    Ok((free.await?, "free"))
}

/// Leaves room inside the Lambda timeout after a calculation used its whole deadline.
const STALE_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn calculate(
    app: &App,
    network: &RuntimeNetwork,
    account: Address,
    force_refresh: bool,
) -> Result<CalculatedScore, Error> {
    let error = match tokio::time::timeout(
        std::time::Duration::from_millis(app.work_policy.calculation_timeout_ms),
        calculate_inner(app, network, account, force_refresh),
    )
    .await
    {
        Ok(Ok(calculated)) => return Ok(calculated),
        Ok(Err(error)) => error,
        Err(_) => "score calculation deadline exceeded".into(),
    };
    // An older score still lets the holder claim: settlement computes the real one itself.
    let stored = tokio::time::timeout(STALE_LOAD_TIMEOUT, app.load(network, account)).await;
    stale_score(stored.ok().and_then(Result::ok).flatten().as_ref(), error)
}

/// The last saved score, or the original failure when there is none.
fn stale_score(stored: Option<&StoredCheckpoint>, error: Error) -> Result<CalculatedScore, Error> {
    match deferred_score(stored, "stale") {
        Ok(calculated) => {
            eprintln!("serving the last saved score: {error}");
            Ok(calculated)
        }
        Err(_) => Err(error),
    }
}

async fn calculate_inner(
    app: &App,
    network: &RuntimeNetwork,
    account: Address,
    force_refresh: bool,
) -> Result<CalculatedScore, Error> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let epoch = completed_utc_epoch(now).ok_or("score clock predates first UTC day")?;
    let cache_max_age = daily_cache_max_age(epoch, now);
    let stored = app.load(network, account).await?;
    if let Some(mut snapshot) = stored
        .as_ref()
        .filter(|value| {
            is_current_daily_snapshot(
                value.snapshot_epoch,
                value.snapshot.as_ref().map_or(0, |s| s.snapshot_version),
                epoch,
            ) && (!force_refresh || refresh_throttled(value.last_refresh_at, now))
        })
        .and_then(|value| value.snapshot.clone())
    {
        snapshot.cache_status = if force_refresh {
            "refresh-throttled"
        } else {
            "daily-hit"
        }
        .to_owned();
        snapshot.log_requests = "0".to_owned();
        return Ok(CalculatedScore {
            value: serde_json::to_value(snapshot)?,
            cache_max_age: if force_refresh { 0 } else { cache_max_age },
        });
    }
    let key = checkpoint_key(network.score.chain_id, network.registry, account);
    let Some(lease) = app
        .acquire(&key, epoch, stored.as_ref().map(|s| s.version), now)
        .await?
    else {
        // A new holder may already have committed since our read. Never replay on CAS loss.
        let latest = app.load(network, account).await?;
        return deferred_score(latest.as_ref(), "updating");
    };
    if !app
        .reserve_budget(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
        .await?
    {
        return deferred_score(stored.as_ref(), "work-throttled");
    }
    // All historical RPC, including reference lookup and fallback replay, is after admission.
    // Paid RPC first: the free ones refuse or stall on the log ranges a score needs, so asking
    // them first only made the visitor wait.
    let compute =
        |rpc| compute_with_rpc(rpc, network, account, epoch, force_refresh, stored.as_ref());
    let (outcome, source) = match network.fallback_rpc.as_ref() {
        Some(paid) => {
            paid_then_free(
                app.work_policy.paid_rpc_timeout(),
                compute(paid),
                compute(&network.rpc),
            )
            .await?
        }
        None => (compute(&network.rpc).await?, "free"),
    };
    let Some((snapshot, checkpoint)) = outcome else {
        return deferred_score(stored.as_ref(), "updating");
    };
    // One line per computed score so provider usage and cost can be tracked from logs.
    eprintln!(
        "score computed via {source} rpc for chain {} account {account}: logRequests={}",
        network.score.chain_id, snapshot.log_requests,
    );
    let cursor_block = snapshot.reference_block.parse::<u64>()?;
    let value = serde_json::to_value(&snapshot)?;
    if app
        .save(
            network,
            account,
            &checkpoint,
            &snapshot,
            epoch,
            cursor_block,
            stored.as_ref().map(|value| value.version),
            force_refresh.then_some(now),
            &lease,
        )
        .await?
    {
        return Ok(CalculatedScore {
            value,
            cache_max_age: if force_refresh { 0 } else { cache_max_age },
        });
    }

    // A rejected save must not return its computed result as a fresh snapshot.
    let latest = app.load(network, account).await?;
    deferred_score(latest.as_ref(), "updating")
}

async fn handle(app: Arc<App>, request: Request) -> Result<Response<Body>, Error> {
    if request.method().as_str() != "GET" {
        return response(
            405,
            &serde_json::json!({ "error": "METHOD_NOT_ALLOWED" }),
            &app.allowed_origin,
            None,
        );
    }
    if let Some(pool_request) = pool_history_request_from_path(request.uri().path()) {
        let Ok(chain_id) = pool_request else {
            return response(
                400,
                &serde_json::json!({ "error": "INVALID_REQUEST" }),
                &app.allowed_origin,
                None,
            );
        };
        let Some(network) = app.networks.get(&chain_id) else {
            return response(
                404,
                &serde_json::json!({ "error": "UNSUPPORTED_CHAIN" }),
                &app.allowed_origin,
                None,
            );
        };
        return match pool_history(&app, network).await {
            Ok((snapshot, max_age)) => response(200, &snapshot, &app.allowed_origin, Some(max_age)),
            Err(error) => {
                eprintln!("pool history unavailable for chain {chain_id}: {error}");
                response(
                    503,
                    &serde_json::json!({ "error": "POOL_HISTORY_UNAVAILABLE" }),
                    &app.allowed_origin,
                    None,
                )
            }
        };
    }
    if let Some(list_request) = score_list_request_from_path(request.uri().path()) {
        let chain_id = match list_request {
            Ok(ScoreListRequest::Explicit { chain_id }) => chain_id,
            Ok(ScoreListRequest::Legacy) => match legacy_chain_id(&app.networks) {
                Some(chain_id) => chain_id,
                None => {
                    return response(
                        404,
                        &serde_json::json!({ "error": "LEGACY_ROUTE_AMBIGUOUS" }),
                        &app.allowed_origin,
                        None,
                    );
                }
            },
            Err(()) => {
                return response(
                    400,
                    &serde_json::json!({ "error": "INVALID_REQUEST" }),
                    &app.allowed_origin,
                    None,
                );
            }
        };
        let Some(network) = app.networks.get(&chain_id) else {
            return response(
                404,
                &serde_json::json!({ "error": "UNSUPPORTED_CHAIN" }),
                &app.allowed_origin,
                None,
            );
        };
        return match app.list_scores(network).await {
            Ok(accounts) => response(
                200,
                &serde_json::json!({
                    "chainId": chain_id.to_string(),
                    "registry": network.registry.to_string(),
                    "count": accounts.len(),
                    "accounts": accounts,
                }),
                &app.allowed_origin,
                Some(SCORE_LIST_CACHE_SECONDS),
            ),
            Err(error) => {
                eprintln!("score list failed for chain {chain_id}: {error}");
                response(
                    503,
                    &serde_json::json!({ "error": "SCORE_LIST_UNAVAILABLE" }),
                    &app.allowed_origin,
                    None,
                )
            }
        };
    }
    let score_request = match score_request_from_path(request.uri().path()) {
        Some(Ok(request)) => request,
        Some(Err(())) => {
            return response(
                400,
                &serde_json::json!({ "error": "INVALID_REQUEST" }),
                &app.allowed_origin,
                None,
            );
        }
        None => {
            return response(
                404,
                &serde_json::json!({ "error": "NOT_FOUND" }),
                &app.allowed_origin,
                None,
            );
        }
    };
    let (chain_id, account) = match score_request {
        ScoreRequest::Explicit { chain_id, account } => (chain_id, account),
        ScoreRequest::Legacy { account } if legacy_chain_id(&app.networks).is_some() => (
            legacy_chain_id(&app.networks).expect("checked above"),
            account,
        ),
        ScoreRequest::Legacy { .. } => {
            return response(
                404,
                &serde_json::json!({ "error": "LEGACY_ROUTE_AMBIGUOUS" }),
                &app.allowed_origin,
                None,
            );
        }
    };
    let Some(network) = app.networks.get(&chain_id) else {
        return response(
            404,
            &serde_json::json!({ "error": "UNSUPPORTED_CHAIN" }),
            &app.allowed_origin,
            None,
        );
    };
    let force_refresh = refresh_requested(request.uri().query());
    match calculate(&app, network, account, force_refresh).await {
        Ok(calculated) => response(
            200,
            &calculated.value,
            &app.allowed_origin,
            Some(calculated.cache_max_age),
        ),
        Err(error) => {
            eprintln!("score calculation failed for chain {chain_id} account {account}: {error}");
            response(
                503,
                &serde_json::json!({ "error": "SCORE_UNAVAILABLE" }),
                &app.allowed_origin,
                None,
            )
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let region = required("AWS_REGION")?;
    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(Region::new(region))
        .load()
        .await;
    let app = Arc::new(App {
        dynamodb: aws_sdk_dynamodb::Client::new(&sdk),
        table: required("USD8_SCORE_TABLE")?,
        work_policy: WorkPolicy::from_json(
            env::var("USD8_SCORE_WORK_POLICY_JSON").ok().as_deref(),
        )?,
        networks: runtime_networks(fallback_drpc_key(&sdk).await?.as_deref())?,
        allowed_origin: required("USD8_ALLOWED_ORIGIN")?,
    });
    lambda_http::run(service_fn(move |request| handle(app.clone(), request))).await
}

#[cfg(test)]
#[path = "../runtime_tests.rs"]
mod runtime_tests;

#[cfg(test)]
mod tests {
    use super::{
        DAILY_EPOCH_SECONDS, IncrementalScoreError, ScoreRequest, checkpoint_key,
        completed_utc_epoch, configured_networks, daily_cache_max_age, decode_checkpoint_payload,
        is_current_daily_snapshot, network_configs_from_json, refresh_requested, refresh_throttled,
        response, score_request_from_path, unavailable_checkpoint_history,
    };
    use std::str::FromStr;
    use usd8_settlement::Address;
    use usd8_settlement::chain::ChainError;
    use usd8_settlement::rpc::RpcError;

    #[test]
    fn pool_history_route_accepts_an_explicit_chain_only() {
        assert_eq!(
            super::pool_history_request_from_path("/pools/1"),
            Some(Ok(1))
        );
        assert_eq!(
            super::pool_history_request_from_path("/pools/1/"),
            Some(Ok(1))
        );
        assert_eq!(
            super::pool_history_request_from_path("/pools/0"),
            Some(Err(()))
        );
        assert_eq!(
            super::pool_history_request_from_path("/pools/abc"),
            Some(Err(()))
        );
        assert_eq!(
            super::pool_history_request_from_path("/pools/"),
            Some(Err(()))
        );
        assert_eq!(
            super::pool_history_request_from_path("/pools/1/extra"),
            None
        );
        assert_eq!(super::pool_history_request_from_path("/pools"), None);
        assert_eq!(super::pool_history_request_from_path("/scores/1"), None);
    }

    #[test]
    fn pool_history_rows_never_match_the_score_list_prefix() {
        let registry = Address::from_str("0x9bff24a44bb20f8d1f1de86eca56295c5bb46430").unwrap();
        let key = super::pool_history_key(1, registry);
        assert!(!key.starts_with(&format!("1#{registry}#")));
        assert_eq!(key, format!("pool-history#1#{registry}"));
    }

    #[test]
    fn pool_history_caches_until_midnight_only_for_today() {
        let epoch = 20 * DAILY_EPOCH_SECONDS;
        let snapshot = |day: u64| usd8_score_api::pool_history::PoolHistorySnapshot {
            version: usd8_score_api::pool_history::POOL_HISTORY_VERSION,
            chain_id: "1".into(),
            registry: "0x0".into(),
            epoch: day.to_string(),
            reference_block: "1".into(),
            reference_timestamp: "1".into(),
            window_seconds: "1".into(),
            pools: vec![],
            log_requests: "0".into(),
            cache_status: "computed".into(),
        };
        assert_eq!(
            super::pool_history_max_age(&snapshot(epoch), epoch, epoch + 600),
            DAILY_EPOCH_SECONDS - 600
        );
        assert_eq!(
            super::pool_history_max_age(&snapshot(epoch - DAILY_EPOCH_SECONDS), epoch, epoch + 600),
            super::POOL_HISTORY_CATCH_UP_MAX_AGE
        );
    }

    #[test]
    fn score_list_route_accepts_bare_and_explicit_chain_paths_only() {
        assert!(matches!(
            super::score_list_request_from_path("/scores"),
            Some(Ok(super::ScoreListRequest::Legacy))
        ));
        assert!(matches!(
            super::score_list_request_from_path("/scores/"),
            Some(Ok(super::ScoreListRequest::Legacy))
        ));
        assert!(matches!(
            super::score_list_request_from_path("/scores/11155111"),
            Some(Ok(super::ScoreListRequest::Explicit {
                chain_id: 11_155_111
            }))
        ));
        assert!(matches!(
            super::score_list_request_from_path("/scores/0"),
            Some(Err(()))
        ));
        assert!(matches!(
            super::score_list_request_from_path("/scores/abc"),
            Some(Err(()))
        ));
        assert!(super::score_list_request_from_path("/scores/1/extra").is_none());
        assert!(super::score_list_request_from_path("/score/0x1").is_none());
    }

    #[test]
    fn score_list_sorts_by_total_score_with_decimal_strings_of_any_length() {
        let row = |account: &str, score: &str| super::ListedScore {
            account: account.to_owned(),
            gross_earned_score: score.to_owned(),
            available_score: "0".to_owned(),
            score_spent: "0".to_owned(),
            reference_block: "1".to_owned(),
            snapshot_timestamp: "1".to_owned(),
            last_refresh_at: None,
        };
        let mut rows = vec![
            row("0xb", "9"),
            row("0xa", "100000000000000000000000000000000000000000"),
            row("0xc", "10"),
            row("0xd", "10"),
        ];
        super::sort_listed_scores(&mut rows);
        let order: Vec<_> = rows.iter().map(|r| r.account.as_str()).collect();
        assert_eq!(order, ["0xa", "0xc", "0xd", "0xb"]);
    }

    #[test]
    fn legacy_routes_serve_the_single_network_or_sepolia_when_several_are_configured() {
        let networks = |json: &str| {
            super::runtime_networks_from_configs(
                super::network_configs_from_json(json).unwrap(),
                None,
            )
            .unwrap()
        };
        let sepolia = r#"{"chainId":11155111,"name":"Sepolia","registry":"0x9BfF24a44Bb20F8D1f1dE86EcA56295c5Bb46430","rpcUrl":"https://rpc.sepolia.ethpandaops.io"}"#;
        let mainnet = r#"{"chainId":1,"name":"Ethereum","registry":"0x9BfF24a44Bb20F8D1f1dE86EcA56295c5Bb46430","rpcUrl":"https://eth.drpc.org"}"#;
        assert_eq!(
            super::legacy_chain_id(&networks(&format!("[{mainnet}]"))),
            Some(1)
        );
        assert_eq!(
            super::legacy_chain_id(&networks(&format!("[{sepolia}]"))),
            Some(11_155_111)
        );
        assert_eq!(
            super::legacy_chain_id(&networks(&format!("[{mainnet},{sepolia}]"))),
            Some(11_155_111)
        );
        let other = r#"{"chainId":10,"name":"Other","registry":"0x9BfF24a44Bb20F8D1f1dE86EcA56295c5Bb46430","rpcUrl":"https://example.invalid"}"#;
        assert_eq!(
            super::legacy_chain_id(&networks(&format!("[{mainnet},{other}]"))),
            None
        );
    }

    #[test]
    fn fallback_rpc_is_optional_keyed_only_for_drpc_and_rejects_blank_urls() {
        let registry = "0x9BfF24a44Bb20F8D1f1dE86EcA56295c5Bb46430";
        let profile = |fallback: &str| {
            format!(
                r#"[{{"chainId":1,"name":"Ethereum","registry":"{registry}","rpcUrl":"https://mainnet.gateway.tenderly.co"{fallback}}}]"#
            )
        };
        // Omitted: primary only.
        let plain = super::runtime_networks_from_configs(
            super::network_configs_from_json(&profile("")).unwrap(),
            Some("test-key"),
        )
        .unwrap();
        assert!(plain[&1].fallback_rpc.is_none());
        // dRPC fallback with a key.
        let keyed = super::runtime_networks_from_configs(
            super::network_configs_from_json(&profile(
                r#","fallbackRpcUrl":"https://lb.drpc.org/ogrpc?network=ethereum""#,
            ))
            .unwrap(),
            Some("test-key"),
        )
        .unwrap();
        assert!(keyed[&1].fallback_rpc.is_some());
        // The key is never sent to a non-dRPC fallback.
        assert!(
            super::runtime_networks_from_configs(
                super::network_configs_from_json(&profile(
                    r#","fallbackRpcUrl":"https://example.invalid""#,
                ))
                .unwrap(),
                Some("test-key"),
            )
            .is_err()
        );
        // Blank fallback URL is a misconfiguration.
        assert!(network_configs_from_json(&profile(r#","fallbackRpcUrl":" ""#)).is_err());
    }

    #[test]
    fn work_policy_defaults_the_primary_rpc_share_and_bounds_it() {
        let base = r#""calculationTimeoutMs":20000,"leaseSeconds":30,"failureCooldownSeconds":30,"budgetWindowSeconds":60,"budgetMaxAttempts":10"#;
        let legacy = super::WorkPolicy::from_json(Some(&format!("{{{base}}}"))).unwrap();
        assert_eq!(legacy.primary_rpc_timeout_ms, 8_000);
        assert_eq!(super::WorkPolicy::default().primary_rpc_timeout_ms, 8_000);
        let custom =
            super::WorkPolicy::from_json(Some(&format!("{{{base},\"primaryRpcTimeoutMs\":5000}}")))
                .unwrap();
        assert_eq!(custom.primary_rpc_timeout_ms, 5_000);
        assert!(
            super::WorkPolicy::from_json(Some(&format!(
                "{{{base},\"primaryRpcTimeoutMs\":30000}}"
            )))
            .is_err()
        );
        assert!(
            super::WorkPolicy::from_json(Some(&format!("{{{base},\"primaryRpcTimeoutMs\":0}}")))
                .is_err()
        );
    }

    #[test]
    fn route_accepts_the_existing_legacy_api_gateway_shape_or_an_explicit_chain() {
        let account = "0x1111111111111111111111111111111111111111";
        let explicit = score_request_from_path(&format!("/score/11155111/{account}"))
            .unwrap()
            .unwrap();
        match explicit {
            ScoreRequest::Explicit {
                chain_id,
                account: parsed,
            } => {
                assert_eq!(chain_id, 11_155_111);
                assert_eq!(parsed.to_string(), account);
            }
            ScoreRequest::Legacy { .. } => panic!("expected an explicit-chain route"),
        }
        assert!(
            score_request_from_path(&format!("/score/not-a-chain/{account}"))
                .unwrap()
                .is_err()
        );
        let legacy = score_request_from_path(&format!("/score/{account}"))
            .unwrap()
            .unwrap();
        assert!(matches!(legacy, ScoreRequest::Legacy { .. }));
        assert!(score_request_from_path(&format!("/score/11155111/{account}/extra")).is_none());
    }

    #[test]
    fn the_paid_rpc_leaves_time_for_the_free_one() {
        let mut policy = super::WorkPolicy {
            calculation_timeout_ms: 25_000,
            primary_rpc_timeout_ms: 4_000,
            ..Default::default()
        };
        assert_eq!(policy.paid_rpc_timeout().as_millis(), 21_000);
        policy.primary_rpc_timeout_ms = 25_000;
        assert_eq!(policy.paid_rpc_timeout().as_millis(), 12_500);
    }

    #[tokio::test]
    async fn the_free_rpc_is_asked_only_when_the_paid_one_fails_or_stalls() {
        let limit = std::time::Duration::from_millis(20);
        let unused = async { panic!("the free RPC was asked") };
        let answer = super::paid_then_free(limit, async { Ok(1) }, unused).await;
        assert_eq!(answer.unwrap(), (1, "paid"));

        let answer = super::paid_then_free(limit, async { Err("down".into()) }, async { Ok(2) });
        assert_eq!(answer.await.unwrap(), (2, "free"));

        let answer = super::paid_then_free(limit, std::future::pending(), async { Ok(3) });
        assert_eq!(answer.await.unwrap(), (3, "free"));

        let failed = async { Err::<u8, _>("free down".into()) };
        let answer = super::paid_then_free(limit, async { Err("down".into()) }, failed).await;
        assert_eq!(answer.unwrap_err().to_string(), "free down");
    }

    #[test]
    fn refresh_query_requires_an_explicit_one_value() {
        assert!(refresh_requested(Some("refresh=1")));
        assert!(refresh_requested(Some("other=x&refresh=1")));
        assert!(!refresh_requested(None));
        assert!(!refresh_requested(Some("refresh=0")));
        assert!(!refresh_requested(Some("refresh=true")));
    }

    #[test]
    fn refresh_is_throttled_for_five_minutes_after_the_latest_snapshot() {
        assert!(refresh_throttled(Some(1000), 1299));
        assert!(!refresh_throttled(Some(1000), 1300));
        assert!(!refresh_throttled(None, 1001));
    }

    #[test]
    fn incompatible_cached_snapshot_keeps_its_incremental_checkpoint() {
        let payload = r#"{
            "checkpoint": {
                "schemaVersion": 1,
                "chainId": "11155111",
                "registry": "0x2222222222222222222222222222222222222222",
                "account": "0x1111111111111111111111111111111111111111",
                "tokens": [],
                "visibleTokens": []
            },
            "snapshot": {},
            "snapshotEpoch": 1786320000
        }"#;

        let (checkpoint, snapshot, snapshot_epoch) = decode_checkpoint_payload(payload).unwrap();

        assert_eq!(checkpoint.chain_id, "11155111");
        assert!(snapshot.is_none());
        assert!(snapshot_epoch.is_none());
    }

    #[test]
    fn fixed_daily_epoch_uses_the_completed_utc_day() {
        assert_eq!(completed_utc_epoch(DAILY_EPOCH_SECONDS - 1), None);
        assert_eq!(
            completed_utc_epoch(7 * DAILY_EPOCH_SECONDS + 12),
            Some(7 * DAILY_EPOCH_SECONDS)
        );
    }

    #[test]
    fn daily_snapshot_cache_expires_at_the_next_utc_epoch() {
        let epoch = 7 * DAILY_EPOCH_SECONDS;
        assert_eq!(
            daily_cache_max_age(epoch, epoch + 3),
            DAILY_EPOCH_SECONDS - 3
        );
        assert_eq!(daily_cache_max_age(epoch, epoch + DAILY_EPOCH_SECONDS), 0);
    }

    #[test]
    fn daily_snapshot_is_only_reused_for_the_same_epoch() {
        let epoch = 7 * DAILY_EPOCH_SECONDS;
        assert!(is_current_daily_snapshot(
            Some(epoch),
            usd8_score_api::SCORE_SNAPSHOT_VERSION,
            epoch
        ));
        assert!(!is_current_daily_snapshot(Some(epoch), 0, epoch));
        assert!(!is_current_daily_snapshot(
            Some(epoch),
            usd8_score_api::SCORE_SNAPSHOT_VERSION,
            epoch + DAILY_EPOCH_SECONDS
        ));
        assert!(!is_current_daily_snapshot(
            None,
            usd8_score_api::SCORE_SNAPSHOT_VERSION,
            epoch
        ));
    }

    #[test]
    fn daily_snapshot_response_expires_at_the_requested_epoch_boundary() {
        let response = response(
            200,
            &serde_json::json!({ "score": "1" }),
            "https://usd8.fi",
            Some(86_123),
        )
        .unwrap();
        assert_eq!(
            response.headers().get("cache-control").unwrap(),
            "public, max-age=86123, s-maxage=86123"
        );
    }

    #[test]
    fn existing_sepolia_environment_is_a_safe_single_chain_fallback() {
        let configs = configured_networks(
            None,
            Some("0x2222222222222222222222222222222222222222"),
            None,
        )
        .unwrap();
        let config = configs.get(&11_155_111).unwrap();
        assert_eq!(config.name, "Sepolia");
        assert_eq!(
            config.registry,
            "0x2222222222222222222222222222222222222222"
        );
        assert_eq!(config.rpc_url, "https://rpc.sepolia.ethpandaops.io");
    }

    #[test]
    fn unavailable_historical_checkpoint_is_recomputed_without_the_cache() {
        let error = IncrementalScoreError::Chain(ChainError::Rpc(RpcError::JsonRpc {
            code: -32_000,
            message: "historical state 0x123 is not available".to_owned(),
        }));
        assert!(unavailable_checkpoint_history(&error));
        let current_state_error =
            IncrementalScoreError::Chain(ChainError::Rpc(RpcError::JsonRpc {
                code: -32_000,
                message: "execution reverted".to_owned(),
            }));
        assert!(!unavailable_checkpoint_history(&current_state_error));
    }

    #[test]
    fn dynamodb_key_is_chain_registry_and_account_scoped() {
        let registry = Address::from_str("0x2222222222222222222222222222222222222222").unwrap();
        let account = Address::from_str("0x1111111111111111111111111111111111111111").unwrap();
        let key = checkpoint_key(11_155_111, registry, account);
        assert!(key.ends_with(
            "#0x2222222222222222222222222222222222222222#0x1111111111111111111111111111111111111111"
        ));
        assert_ne!(key, checkpoint_key(1, registry, account));
    }

    #[test]
    fn startup_configuration_is_an_allowlist_with_unique_chain_ids() {
        let config = network_configs_from_json(
            r#"[{"chainId":11155111,"name":"Sepolia","registry":"0x2222222222222222222222222222222222222222","rpcUrl":"https://ethereum-sepolia-rpc.publicnode.com"}]"#,
        )
        .unwrap();
        assert_eq!(config.get(&11_155_111).unwrap().name, "Sepolia");
        assert!(network_configs_from_json(
            r#"[{"chainId":1,"name":"Ethereum","registry":"0x2222222222222222222222222222222222222222","rpcUrl":"https://ethereum-rpc.publicnode.com"},{"chainId":1,"name":"Ethereum","registry":"0x3333333333333333333333333333333333333333","rpcUrl":"https://ethereum-rpc.publicnode.com"}]"#,
        )
        .is_err());
    }
}

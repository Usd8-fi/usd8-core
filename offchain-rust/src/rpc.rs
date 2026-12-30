use async_trait::async_trait;
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::Semaphore;

const TRUSTED_DRPC_HOSTS: [&str; 2] = ["lb.drpc.org", "lb.drpc.live"];
const DRPC_HEADER: HeaderName = HeaderName::from_static("drpc-key");
const MAX_RPC_TIMEOUT_MS: u64 = 120_000;
const MAX_RPC_RETRIES: u32 = 8;
const MAX_RPC_RETRY_DELAY_MS: u64 = 10_000;
const DEFAULT_RPC_RESPONSE_BYTE_CAP: usize = 16 * 1024 * 1024;
/// At most this many responses are in memory at once, each up to the byte limit above.
pub(crate) const MAX_CONCURRENT_REQUESTS: usize = 16;
/// Give up on an attempt that delivers nothing for this long, doubling on every retry. About
/// one in fifteen wide log queries hangs on a slow dRPC node while a repeat takes 0.2 s. A
/// large response that is still arriving may use the caller's full timeout.
const FIRST_STALL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// A provider's wording never narrows the other ranges below this, so a refusal that only
/// looks like a width limit cannot turn the whole history into single-block requests.
const MIN_LEARNED_WIDTH: u64 = 256;
/// A refused range is split into this many parts: fewer rounds than halving, and fewer slow
/// queries when most parts are refused again.
const SPLIT_INTO: u64 = 10;
/// Retries of one log query. After that the reader checks whether the provider still answers
/// and splits the range, which helps more than repeating a query that is too heavy.
const MAX_LOG_RETRIES: u32 = 2;
const MAX_TOPIC_OPTIONS: usize = 64;
pub(crate) const MAX_BATCH_METHODS: usize = 256;
pub(crate) const MAX_BATCH_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RpcMetrics {
    pub logical_requests: u64,
    pub transport_attempts: u64,
    pub transport_responses: u64,
    pub transport_retries: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogMetrics {
    pub requests: u64,
    pub splits: u64,
    pub errors: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Error)]
pub enum RpcError {
    #[error("RPC transport does not support JSON-RPC batching")]
    UnsupportedBatch,
    #[error("RPC batch exceeds 256 methods or 1048576 encoded request bytes")]
    InvalidBatch,
    #[error("invalid RPC endpoint")]
    InvalidEndpoint,
    #[error("unsupported RPC endpoint scheme")]
    UnsupportedScheme,
    #[error("refusing to send DRPC_KEY to untrusted RPC endpoint")]
    UntrustedDrpcEndpoint,
    #[error("RPC timeout must be between 1 and {maximum_ms} milliseconds")]
    InvalidTimeout { maximum_ms: u64 },
    #[error("invalid RPC retry policy")]
    InvalidRetryPolicy,
    #[error("RPC response-byte limit must be between 1 and {maximum} bytes")]
    InvalidResponseLimit { maximum: usize },
    #[error("invalid DRPC_KEY header value")]
    InvalidDrpcKey,
    #[error("RPC transport failed for {method}: {message}")]
    Transport { method: String, message: String },
    #[error("RPC HTTP status {status} for {method}")]
    HttpStatus { method: String, status: u16 },
    #[error("invalid JSON-RPC response for {method}: {message}")]
    InvalidResponse { method: String, message: String },
    #[error("RPC response exceeds {limit}-byte limit for {method}")]
    ResponseTooLarge { method: String, limit: usize },
    #[error("JSON-RPC error {code}: {message}")]
    JsonRpc { code: i64, message: String },
    #[error("invalid RPC log: {0}")]
    InvalidLog(String),
    #[error("max log range must be positive")]
    InvalidLogPolicy,
    #[error("RPC budget exceeded: {0}")]
    LogBudgetExceeded(&'static str),
}

pub fn validate_rpc_endpoint(endpoint: &str, has_drpc_key: bool) -> Result<Url, RpcError> {
    let url = Url::parse(endpoint).map_err(|_| RpcError::InvalidEndpoint)?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(RpcError::UnsupportedScheme);
    }
    if has_drpc_key {
        let trusted = url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| TRUSTED_DRPC_HOSTS.contains(&host))
            && url.port().is_none_or(|port| port == 443)
            && url.username().is_empty()
            && url.password().is_none();
        if !trusted {
            return Err(RpcError::UntrustedDrpcEndpoint);
        }
    }
    Ok(url)
}

#[derive(Default)]
struct AtomicMetrics {
    logical_requests: AtomicU64,
    transport_attempts: AtomicU64,
    transport_responses: AtomicU64,
    transport_retries: AtomicU64,
}

impl AtomicMetrics {
    fn snapshot(&self) -> RpcMetrics {
        RpcMetrics {
            logical_requests: self.logical_requests.load(Ordering::Relaxed),
            transport_attempts: self.transport_attempts.load(Ordering::Relaxed),
            transport_responses: self.transport_responses.load(Ordering::Relaxed),
            transport_retries: self.transport_retries.load(Ordering::Relaxed),
        }
    }
}

pub struct HttpRpc {
    endpoint: Url,
    client: reqwest::Client,
    permits: Semaphore,
    next_id: AtomicU64,
    metrics: Arc<AtomicMetrics>,
    retry_count: u32,
    retry_delay_ms: u64,
    response_byte_cap: usize,
}

impl HttpRpc {
    pub fn new(endpoint: &str, drpc_key: Option<&str>, timeout_ms: u64) -> Result<Self, RpcError> {
        Self::new_with_retry_delay(endpoint, drpc_key, timeout_ms, 5, 200)
    }

    pub fn new_with_retry_delay(
        endpoint: &str,
        drpc_key: Option<&str>,
        timeout_ms: u64,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Result<Self, RpcError> {
        Self::new_with_retry_delay_and_response_limit(
            endpoint,
            drpc_key,
            timeout_ms,
            retry_count,
            retry_delay_ms,
            DEFAULT_RPC_RESPONSE_BYTE_CAP,
        )
    }

    pub fn new_with_retry_delay_and_response_limit(
        endpoint: &str,
        drpc_key: Option<&str>,
        timeout_ms: u64,
        retry_count: u32,
        retry_delay_ms: u64,
        response_byte_cap: usize,
    ) -> Result<Self, RpcError> {
        let proxy_url = (std::env::var("USD8_ENCLAVE_PROXY").as_deref() == Ok("1"))
            .then_some("http://127.0.0.1:8080");
        Self::new_inner(
            endpoint,
            drpc_key,
            timeout_ms,
            retry_count,
            retry_delay_ms,
            response_byte_cap,
            proxy_url,
        )
    }

    pub fn new_with_https_proxy(
        endpoint: &str,
        drpc_key: Option<&str>,
        timeout_ms: u64,
        proxy_url: &str,
    ) -> Result<Self, RpcError> {
        Self::new_inner(
            endpoint,
            drpc_key,
            timeout_ms,
            5,
            200,
            DEFAULT_RPC_RESPONSE_BYTE_CAP,
            Some(proxy_url),
        )
    }

    fn new_inner(
        endpoint: &str,
        drpc_key: Option<&str>,
        timeout_ms: u64,
        retry_count: u32,
        retry_delay_ms: u64,
        response_byte_cap: usize,
        proxy_url: Option<&str>,
    ) -> Result<Self, RpcError> {
        if timeout_ms == 0 || timeout_ms > MAX_RPC_TIMEOUT_MS {
            return Err(RpcError::InvalidTimeout {
                maximum_ms: MAX_RPC_TIMEOUT_MS,
            });
        }
        if retry_count > MAX_RPC_RETRIES || retry_delay_ms > MAX_RPC_RETRY_DELAY_MS {
            return Err(RpcError::InvalidRetryPolicy);
        }
        if response_byte_cap == 0 || response_byte_cap > DEFAULT_RPC_RESPONSE_BYTE_CAP {
            return Err(RpcError::InvalidResponseLimit {
                maximum: DEFAULT_RPC_RESPONSE_BYTE_CAP,
            });
        }
        let endpoint = validate_rpc_endpoint(endpoint, drpc_key.is_some())?;
        let mut headers = HeaderMap::new();
        if let Some(key) = drpc_key {
            let mut value = HeaderValue::from_str(key).map_err(|_| RpcError::InvalidDrpcKey)?;
            value.set_sensitive(true);
            headers.insert(DRPC_HEADER, value);
        }
        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .redirect(Policy::none())
            .timeout(Duration::from_millis(timeout_ms));
        if let Some(proxy_url) = proxy_url {
            let proxy = reqwest::Proxy::https(proxy_url).map_err(|error| RpcError::Transport {
                method: "proxy initialization".to_owned(),
                message: error.to_string(),
            })?;
            builder = builder.proxy(proxy);
        }
        let client = builder.build().map_err(|error| RpcError::Transport {
            method: "client initialization".to_owned(),
            message: error.to_string(),
        })?;
        Ok(Self {
            endpoint,
            client,
            permits: Semaphore::new(MAX_CONCURRENT_REQUESTS),
            next_id: AtomicU64::new(1),
            metrics: Arc::new(AtomicMetrics::default()),
            retry_count,
            retry_delay_ms,
            response_byte_cap,
        })
    }

    pub fn metrics(&self) -> RpcMetrics {
        self.metrics.snapshot()
    }

    fn transport_error(method: &str, error: &reqwest::Error) -> RpcError {
        RpcError::Transport {
            method: method.to_owned(),
            message: if error.is_timeout() {
                "request timed out".to_owned()
            } else if error.is_connect() {
                "connection failed".to_owned()
            } else if error.is_body() {
                "response body failed".to_owned()
            } else {
                "request failed".to_owned()
            },
        }
    }

    async fn send_attempt(
        &self,
        method: &str,
        body: &Value,
        stall: Duration,
    ) -> Result<reqwest::Response, RpcError> {
        self.metrics
            .transport_attempts
            .fetch_add(1, Ordering::Relaxed);
        let request = self.client.post(self.endpoint.clone()).json(body).send();
        match tokio::time::timeout(stall, request)
            .await
            .map_err(|_| Self::stalled(method))?
        {
            Ok(response) => {
                self.metrics
                    .transport_responses
                    .fetch_add(1, Ordering::Relaxed);
                Ok(response)
            }
            Err(error) => Err(Self::transport_error(method, &error)),
        }
    }

    fn stalled(method: &str) -> RpcError {
        RpcError::Transport {
            method: method.to_owned(),
            message: "timed out waiting for data".to_owned(),
        }
    }

    async fn read_body(
        method: &str,
        mut response: reqwest::Response,
        byte_cap: usize,
        stall: Duration,
    ) -> Result<Vec<u8>, RpcError> {
        let too_large = || RpcError::ResponseTooLarge {
            method: method.to_owned(),
            limit: byte_cap,
        };
        let declared = response.content_length();
        if declared.is_some_and(|length| length > byte_cap as u64) {
            return Err(too_large());
        }
        // The declared length is only a hint: never reserve more than the default limit for it.
        let mut bytes = Vec::with_capacity(
            declared
                .unwrap_or(0)
                .min(byte_cap.min(DEFAULT_RPC_RESPONSE_BYTE_CAP) as u64) as usize,
        );
        while let Some(chunk) = tokio::time::timeout(stall, response.chunk())
            .await
            .map_err(|_| Self::stalled(method))?
            .map_err(|error| Self::transport_error(method, &error))?
        {
            bytes
                .len()
                .checked_add(chunk.len())
                .filter(|length| *length <= byte_cap)
                .ok_or_else(too_large)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    async fn complete_attempt(
        &self,
        method: &str,
        body: &Value,
        stall: Duration,
    ) -> Result<Value, RpcError> {
        let response = self.send_attempt(method, body, stall).await?;
        let status = response.status();
        if !status.is_success() {
            let status = status.as_u16();
            // Providers also refuse a request with HTTP 400 and the JSON-RPC error in the
            // body. Keep that error: it decides whether a smaller range can succeed.
            if REFUSAL_STATUSES.contains(&status)
                && let Ok(bytes) =
                    Self::read_body(method, response, MAX_ERROR_BODY_BYTES, stall).await
                && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
                && value.get("error").is_some_and(Value::is_object)
                && value.get("id") == body.get("id")
            {
                return Ok(value);
            }
            return Err(RpcError::HttpStatus {
                method: method.to_owned(),
                status,
            });
        }
        let bytes = Self::read_body(method, response, self.response_byte_cap, stall).await?;
        serde_json::from_slice(&bytes).map_err(|_| RpcError::InvalidResponse {
            method: method.to_owned(),
            message: "body is not valid JSON".to_owned(),
        })
    }

    async fn complete_request(&self, method: &str, body: &Value) -> Result<Value, RpcError> {
        let mut attempt = 0u32;
        let retries = if method == "eth_getLogs" {
            self.retry_count.min(MAX_LOG_RETRIES)
        } else {
            self.retry_count
        };
        loop {
            let stall = FIRST_STALL_TIMEOUT
                .saturating_mul(1 << attempt.min(8))
                .min(MAX_STALL_TIMEOUT);
            let result = self.complete_attempt(method, body, stall).await;
            let retry = match &result {
                // An overloaded provider may answer HTTP 200 with a JSON-RPC error.
                Ok(value) => value
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .is_some_and(unavailable_message),
                Err(error) => Self::retryable(error),
            };
            if !retry || attempt >= retries {
                return result;
            }
            self.metrics
                .transport_retries
                .fetch_add(1, Ordering::Relaxed);
            let multiplier = 1u64 << attempt.min(10);
            tokio::time::sleep(Duration::from_millis(
                self.retry_delay_ms.saturating_mul(multiplier),
            ))
            .await;
            attempt += 1;
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.metrics
            .logical_requests
            .fetch_add(1, Ordering::Relaxed);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut value = self.complete_request(method, &body).await?;
        if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(RpcError::InvalidResponse {
                method: method.to_owned(),
                message: "jsonrpc is not 2.0".to_owned(),
            });
        }
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            return Err(RpcError::InvalidResponse {
                method: method.to_owned(),
                message: "response id does not match request".to_owned(),
            });
        }
        if let Some(error) = value.get("error") {
            let code = error.get("code").and_then(Value::as_i64).ok_or_else(|| {
                RpcError::InvalidResponse {
                    method: method.to_owned(),
                    message: "error object lacks integer code".to_owned(),
                }
            })?;
            let mut message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unspecified provider error")
                .to_owned();
            // Some providers answer "invalid params" and explain the range limit only in
            // `data`. Its text is not copied: it may echo request data.
            if error
                .get("data")
                .and_then(Value::as_str)
                .is_some_and(|data| data.to_ascii_lowercase().contains("block range"))
            {
                message.push_str(" (block range refused)");
            }
            return Err(RpcError::JsonRpc { code, message });
        }
        value
            .as_object_mut()
            .and_then(|object| object.remove("result"))
            .ok_or_else(|| RpcError::InvalidResponse {
                method: method.to_owned(),
                message: "missing result".to_owned(),
            })
    }

    fn retryable(error: &RpcError) -> bool {
        match error {
            RpcError::Transport { .. } => true,
            RpcError::HttpStatus { status, .. } => {
                *status == 408 || *status == 429 || (500..=504).contains(status)
            }
            _ => false,
        }
    }
}

#[async_trait]
pub trait Rpc: Send + Sync {
    /// One transport envelope, ordered results. Never silently degrade to serial requests.
    async fn batch_request(
        &self,
        _method: &str,
        _params: Vec<Value>,
    ) -> Result<Vec<Value>, RpcError> {
        Err(RpcError::UnsupportedBatch)
    }
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError>;
    fn metrics(&self) -> RpcMetrics;
}

#[async_trait]
impl Rpc for HttpRpc {
    async fn batch_request(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Vec<Value>, RpcError> {
        if params.is_empty() || params.len() > MAX_BATCH_METHODS {
            return Err(RpcError::InvalidBatch);
        }
        let count = params.len();
        let first = self
            .next_id
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
                id.checked_add(count as u64)
            })
            .map_err(|_| RpcError::InvalidBatch)?;
        let body = Value::Array(params.into_iter().enumerate().map(|(index, params)| {
            json!({"jsonrpc":"2.0", "id":first + index as u64, "method":method, "params":params})
        }).collect());
        // Count encoded bytes without allocating a potentially unbounded serialization.
        struct ByteBudget(usize);
        impl std::io::Write for ByteBudget {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .checked_sub(bytes.len())
                    .ok_or_else(|| std::io::Error::other("batch request byte cap"))?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        serde_json::to_writer(ByteBudget(MAX_BATCH_BYTES), &body)
            .map_err(|_| RpcError::InvalidBatch)?;
        self.metrics
            .logical_requests
            .fetch_add(count as u64, Ordering::Relaxed);
        let _permit = self.permits.acquire().await.expect("never closed");
        let value = self.complete_request(method, &body).await?;
        let invalid = || RpcError::InvalidResponse {
            method: method.to_owned(),
            message: "invalid batch response envelope or member".to_owned(),
        };
        let members = value
            .as_array()
            .filter(|members| members.len() == count)
            .ok_or_else(invalid)?;
        let mut results = vec![None; count];
        for member in members {
            let id = member
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(invalid)?;
            let index = id
                .checked_sub(first)
                .filter(|i| *i < count as u64)
                .ok_or_else(invalid)? as usize;
            if results[index].is_some()
                || member.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            {
                return Err(invalid());
            }
            if let Some(error) = member.get("error") {
                if member.get("result").is_some() {
                    return Err(invalid());
                }
                let code = error
                    .get("code")
                    .and_then(Value::as_i64)
                    .ok_or_else(invalid)?;
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                // Provider error text can echo credential-bearing URLs or request data.
                return Err(RpcError::JsonRpc {
                    code,
                    message: "batch member failed".to_owned(),
                });
            }
            results[index] = Some(member.get("result").ok_or_else(invalid)?.clone());
        }
        results
            .into_iter()
            .map(|result| result.ok_or_else(invalid))
            .collect()
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let _permit = self.permits.acquire().await.expect("never closed");
        self.call(method, params).await
    }

    fn metrics(&self) -> RpcMetrics {
        self.metrics()
    }
}

/// Refuses every request after the first `limit`. The public score API wraps each calculation
/// in one, so nobody can spend the provider's credit by stuffing blocks and asking for scores.
pub struct LimitedRpc<'a, R: ?Sized> {
    inner: &'a R,
    limit: u64,
    used: AtomicU64,
}

impl<'a, R: Rpc + ?Sized> LimitedRpc<'a, R> {
    pub fn new(inner: &'a R, limit: u64) -> Self {
        Self {
            inner,
            limit,
            used: AtomicU64::new(0),
        }
    }

    fn spend(&self, requests: usize) -> Result<(), RpcError> {
        let used = self.used.fetch_add(requests as u64, Ordering::Relaxed);
        if used.saturating_add(requests as u64) > self.limit {
            return Err(RpcError::LogBudgetExceeded("calculation requests"));
        }
        Ok(())
    }
}

#[async_trait]
impl<R: Rpc + ?Sized> Rpc for LimitedRpc<'_, R> {
    async fn batch_request(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Vec<Value>, RpcError> {
        self.spend(params.len())?;
        self.inner.batch_request(method, params).await
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.spend(1)?;
        self.inner.request(method, params).await
    }

    fn metrics(&self) -> RpcMetrics {
        self.inner.metrics()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RpcLog {
    pub address: String,
    pub topics: Vec<String>,
    pub data: String,
    pub block_number: u64,
    pub transaction_hash: String,
    pub log_index: u64,
}

#[derive(Clone, Debug, Default)]
pub struct LogFilter {
    pub address: String,
    pub topics: Vec<Value>,
}

fn hex_quantity(field: &str, value: &Value) -> Result<u64, RpcError> {
    let text = value
        .as_str()
        .and_then(|value| value.strip_prefix("0x"))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RpcError::InvalidLog(format!("missing {field}")))?;
    u64::from_str_radix(text, 16).map_err(|_| RpcError::InvalidLog(format!("invalid {field}")))
}

fn exact_hex(field: &str, value: &Value, bytes: usize) -> Result<String, RpcError> {
    let text = value
        .as_str()
        .ok_or_else(|| RpcError::InvalidLog(format!("missing {field}")))?;
    let raw = text
        .strip_prefix("0x")
        .filter(|raw| raw.len() == bytes.saturating_mul(2))
        .ok_or_else(|| RpcError::InvalidLog(format!("invalid {field}")))?;
    hex::decode(raw).map_err(|_| RpcError::InvalidLog(format!("invalid {field}")))?;
    Ok(text.to_ascii_lowercase())
}

fn canonical_topic_filter(value: &Value, index: usize) -> Result<Value, RpcError> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::String(_) => Ok(Value::String(exact_hex(
            &format!("filter topics[{index}]"),
            value,
            32,
        )?)),
        Value::Array(options) if !options.is_empty() && options.len() <= MAX_TOPIC_OPTIONS => {
            options
                .iter()
                .enumerate()
                .map(|(option, value)| {
                    exact_hex(&format!("filter topics[{index}][{option}]"), value, 32)
                        .map(Value::String)
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        _ => Err(RpcError::InvalidLog(format!(
            "invalid filter topics[{index}]"
        ))),
    }
}

fn canonical_filter(filter: &LogFilter) -> Result<LogFilter, RpcError> {
    if filter.topics.len() > 4 {
        return Err(RpcError::InvalidLog(
            "filter has more than four topics".to_owned(),
        ));
    }
    Ok(LogFilter {
        address: exact_hex("filter address", &Value::String(filter.address.clone()), 20)?,
        topics: filter
            .topics
            .iter()
            .enumerate()
            .map(|(index, topic)| canonical_topic_filter(topic, index))
            .collect::<Result<_, _>>()?,
    })
}

fn topic_matches(filter: &Value, topic: &str) -> bool {
    match filter {
        Value::Null => true,
        Value::String(expected) => expected == topic,
        Value::Array(options) => options
            .iter()
            .any(|expected| expected.as_str() == Some(topic)),
        _ => false,
    }
}

fn log_matches_filter(log: &RpcLog, filter: &LogFilter) -> bool {
    filter.topics.iter().enumerate().all(|(index, expected)| {
        log.topics
            .get(index)
            .is_some_and(|actual| topic_matches(expected, actual))
    })
}

fn parse_log(value: Value) -> Result<RpcLog, RpcError> {
    match value.get("removed").and_then(Value::as_bool) {
        Some(false) => {}
        Some(true) => {
            return Err(RpcError::InvalidLog(
                "removed log returned for pinned range".to_owned(),
            ));
        }
        None => return Err(RpcError::InvalidLog("missing removed flag".to_owned())),
    }
    let address = exact_hex("address", &value["address"], 20)?;
    let topic_values = value["topics"]
        .as_array()
        .ok_or_else(|| RpcError::InvalidLog("missing topics".to_owned()))?;
    if topic_values.len() > 4 {
        return Err(RpcError::InvalidLog(
            "log has more than four topics".to_owned(),
        ));
    }
    let topics = topic_values
        .iter()
        .enumerate()
        .map(|(index, topic)| exact_hex(&format!("topics[{index}]"), topic, 32))
        .collect::<Result<Vec<_>, _>>()?;
    let data = value["data"]
        .as_str()
        .filter(|value| {
            value
                .strip_prefix("0x")
                .is_some_and(|raw| raw.len().is_multiple_of(2) && hex::decode(raw).is_ok())
        })
        .ok_or_else(|| RpcError::InvalidLog("invalid data".to_owned()))?
        .to_ascii_lowercase();
    Ok(RpcLog {
        address,
        topics,
        data,
        block_number: hex_quantity("blockNumber", &value["blockNumber"])?,
        transaction_hash: exact_hex("transactionHash", &value["transactionHash"], 32)?,
        log_index: hex_quantity("logIndex", &value["logIndex"])?,
    })
}

async fn fetch_logs<R: Rpc + ?Sized>(
    rpc: &R,
    filter: &LogFilter,
    from: u64,
    to: u64,
) -> Result<Vec<RpcLog>, RpcError> {
    let mut request = json!({
        "address": filter.address,
        "fromBlock": format!("0x{from:x}"),
        "toBlock": format!("0x{to:x}")
    });
    if !filter.topics.is_empty() {
        request["topics"] = Value::Array(filter.topics.clone());
    }
    let result = rpc.request("eth_getLogs", json!([request])).await?;
    let values = match result {
        Value::Array(values) => values,
        _ => {
            return Err(RpcError::InvalidResponse {
                method: "eth_getLogs".to_owned(),
                message: "result is not an array".to_owned(),
            });
        }
    };
    let mut logs = Vec::with_capacity(values.len());
    for value in values {
        let log = parse_log(value)?;
        if log.block_number < from || log.block_number > to {
            return Err(RpcError::InvalidLog(format!(
                "log at block {} is outside requested range {from}..={to}",
                log.block_number
            )));
        }
        if log.address != filter.address {
            return Err(RpcError::InvalidLog(
                "log does not match requested address".to_owned(),
            ));
        }
        if !log_matches_filter(&log, filter) {
            return Err(RpcError::InvalidLog(
                "log does not match requested topics".to_owned(),
            ));
        }
        logs.push(log);
    }
    Ok(logs)
}

/// HTTP statuses providers use to refuse one specific request.
const REFUSAL_STATUSES: [u16; 3] = [400, 413, 422];

fn unavailable_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "rate limit",
        "ratelimit",
        "too many requests",
        "timed out",
        "timeout",
        "temporarily",
        "unavailable",
        "overloaded",
        "try again",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogFailure {
    /// The provider answered and will not serve this range: a smaller one may work.
    Refused,
    /// No usable answer after every transport retry.
    Unavailable,
    /// A smaller range cannot help: bad credentials, malformed or mismatched data.
    Fatal,
}

/// Every refusal counts, whatever its wording. Matching known phrases let unknown ones stop
/// settlement ("query returns too many logs", "request exceeded max allowed range").
fn classify(error: &RpcError) -> LogFailure {
    match error {
        RpcError::ResponseTooLarge { .. } => LogFailure::Refused,
        RpcError::Transport { .. } => LogFailure::Unavailable,
        RpcError::HttpStatus { status, .. } if REFUSAL_STATUSES.contains(status) => {
            LogFailure::Refused
        }
        RpcError::HttpStatus { .. } if HttpRpc::retryable(error) => LogFailure::Unavailable,
        // -32601: the method does not exist, at any range.
        RpcError::JsonRpc { code: -32601, .. } => LogFailure::Fatal,
        RpcError::JsonRpc { message, .. } if unavailable_message(message) => {
            LogFailure::Unavailable
        }
        RpcError::JsonRpc { .. } => LogFailure::Refused,
        _ => LogFailure::Fatal,
    }
}

/// True only when the provider refuses the width itself, so every later range should be
/// narrower too. A dense range must not count: one stuffed block would otherwise reduce the
/// whole history to single-block requests.
fn refuses_block_width(error: &RpcError) -> bool {
    let RpcError::JsonRpc { message, .. } = error else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    message.contains("range")
        && !["result", "too many", "size"]
            .iter()
            .any(|dense| message.contains(dense))
}

fn sort_and_check_unique(output: &mut [RpcLog]) -> Result<(), RpcError> {
    output.sort_by_key(|log| (log.block_number, log.log_index));
    let mut seen = HashSet::with_capacity(output.len());
    for log in output.iter() {
        if !seen.insert((log.block_number, log.log_index)) {
            return Err(RpcError::InvalidLog(format!(
                "duplicate log position {}:{}",
                log.block_number, log.log_index
            )));
        }
    }
    Ok(())
}

/// What [`read_logs`] hands over for one range.
pub enum LogPart {
    /// Every matching log of a range, in chain order.
    Logs(Vec<RpcLog>),
    /// The provider answers, but does not serve the logs of these blocks (first and last).
    Unread(u64, u64, RpcError),
}

enum RangeAnswer {
    Logs(Vec<RpcLog>),
    Refused(RpcError),
}

/// Asks for one range. An error means no other range can work either.
async fn read_range<R: Rpc + ?Sized>(
    rpc: &R,
    filter: &LogFilter,
    from: u64,
    to: u64,
) -> Result<RangeAnswer, RpcError> {
    let error = match fetch_logs(rpc, filter, from, to).await {
        Ok(mut logs) => {
            sort_and_check_unique(&mut logs)?;
            return Ok(RangeAnswer::Logs(logs));
        }
        Err(error) => error,
    };
    match classify(&error) {
        LogFailure::Fatal => Err(error),
        LogFailure::Refused => Ok(RangeAnswer::Refused(error)),
        // An outage, or a range so full that the provider gives up on it? Only an outage also
        // affects a trivial request.
        LogFailure::Unavailable => match rpc.request("eth_blockNumber", json!([])).await {
            Ok(_) => Ok(RangeAnswer::Refused(error)),
            Err(_) => Err(error),
        },
    }
}

/// Reads every log matching `filter` in `from_block..=to_block` and hands each piece to
/// `accept`, in no particular order. The settlement enclave and the public score API both use
/// this reader.
///
/// It asks for ranges of at most `max_range` blocks, several at a time. A range the provider
/// does not serve is split, and only the failing parts are split again. Once one is down to
/// `min_range` blocks it is handed over as [`LogPart::Unread`]: anyone can fill blocks with
/// logs, so callers must be able to continue without them.
///
/// A provider could still drop logs silently. This reader cannot see that, so callers must
/// check the result against chain state: replayed balances, or the claim-set hash. It has no
/// overall deadline either: each request is bounded, and callers set their own limit.
pub async fn read_logs<R, E>(
    rpc: &R,
    filter: &LogFilter,
    from_block: u64,
    to_block: u64,
    max_range: u64,
    min_range: u64,
    mut accept: impl FnMut(LogPart) -> Result<(), E>,
) -> Result<LogMetrics, E>
where
    R: Rpc + ?Sized,
    E: From<RpcError>,
{
    if max_range == 0 {
        return Err(RpcError::InvalidLogPolicy.into());
    }
    let filter = &canonical_filter(filter)?;
    let mut metrics = LogMetrics::default();
    if from_block > to_block {
        return Ok(metrics);
    }
    let started = Instant::now();
    let mut width = max_range;
    // Ranges still to read, the next one last. Parts go on top, so this stays short.
    let mut pending = vec![(from_block, to_block)];
    let mut active = FuturesUnordered::new();
    loop {
        while active.len() < MAX_CONCURRENT_REQUESTS
            && let Some((from, mut to)) = pending.pop()
        {
            if to - from >= width {
                pending.push((from + width, to));
                to = from + (width - 1);
            }
            metrics.requests += 1;
            active.push(async move { (from, to, read_range(rpc, filter, from, to).await) });
        }
        let Some((from, to, answer)) = active.next().await else {
            break;
        };
        let error = match answer? {
            RangeAnswer::Logs(logs) => {
                accept(LogPart::Logs(logs))?;
                continue;
            }
            RangeAnswer::Refused(error) => error,
        };
        metrics.errors += 1;
        if to - from < min_range {
            accept(LogPart::Unread(from, to, error))?;
            continue;
        }
        metrics.splits += 1;
        let blocks = to - from + 1;
        let piece = if refuses_block_width(&error) {
            // Take the next narrower step for all ranges. A short last range only says that its
            // own width was refused, so it must not narrow the others further than that.
            while width >= blocks && width > MIN_LEARNED_WIDTH {
                width = width.div_ceil(SPLIT_INTO).max(MIN_LEARNED_WIDTH);
            }
            width.min(blocks.div_ceil(2))
        } else {
            blocks.div_ceil(SPLIT_INTO)
        };
        for index in (0..blocks.div_ceil(piece)).rev() {
            let start = from + index * piece;
            pending.push((start, to.min(start + (piece - 1))));
        }
    }
    metrics.elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    Ok(metrics)
}

/// Every matching log in chain order. Fails if a single block is not served, so it is only for
/// logs nobody can add cheaply, such as claims, and for local tools.
pub async fn get_logs<R: Rpc + ?Sized>(
    rpc: &R,
    filter: &LogFilter,
    from_block: u64,
    to_block: u64,
    max_range: u64,
) -> Result<(Vec<RpcLog>, LogMetrics), RpcError> {
    let mut output = Vec::new();
    let metrics = read_logs(rpc, filter, from_block, to_block, max_range, 1, |part| {
        match part {
            LogPart::Logs(logs) => output.extend(logs),
            LogPart::Unread(_, _, error) => return Err(error),
        }
        Ok(())
    })
    .await?;
    output.sort_by_key(|log| (log.block_number, log.log_index));
    Ok((output, metrics))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drpc_header_is_sensitive_and_never_part_of_url() {
        let endpoint =
            validate_rpc_endpoint("https://lb.drpc.org/ogrpc?network=ethereum", true).unwrap();
        assert!(!endpoint.as_str().contains("secret"));
        let mut value = HeaderValue::from_static("secret");
        value.set_sensitive(true);
        assert!(value.is_sensitive());
    }
}

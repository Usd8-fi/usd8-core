use async_trait::async_trait;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[cfg(any(feature = "lambda", feature = "worker"))]
pub mod completion_verifier;
mod kms_recipient_cms;
#[cfg(any(feature = "lambda", feature = "worker"))]
pub mod settlement_verifier;
#[cfg(feature = "worker")]
pub use kms_recipient_cms::decrypt_kms_recipient_envelope;
pub use kms_recipient_cms::{KmsRecipientEnvelope, parse_kms_recipient_cms};

const MAX_UINT256: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";
const JOB_ID_DOMAIN: &[u8] = b"USD8_TEE_JOB_V4\0";
const UPLOAD_TOKEN_DOMAIN: &[u8] = b"USD8_TEE_UPLOAD_V1\0";
const REQUEST_COMMITMENT_DOMAIN: &[u8] = b"USD8_TEE_REQUEST_V1\0";

pub const JOB_WIRE_SCHEMA_VERSION: u32 = 5;
pub const STORED_REQUEST_SCHEMA_VERSION: u32 = 4;

/// Shared by the enclave response, parent receiver and stored-result reader.
pub const MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
/// Leave room for the signature and terminal envelope added after attestation.
pub const MAX_ARTIFACT_BYTES: usize = MAX_RESULT_BYTES - 64 * 1024;

pub const MAX_STORED_REQUEST_BYTES: usize = 4_096;
pub const MAX_CIPHERTEXT_BYTES: usize = 65_536;
pub const MAX_CIPHERTEXT_B64_BYTES: usize = 4 * MAX_CIPHERTEXT_BYTES.div_ceil(3);
pub const MAX_ACCESS_KEY_ID_BYTES: usize = 256;
pub const MAX_SECRET_ACCESS_KEY_BYTES: usize = 256;
pub const MAX_SESSION_TOKEN_BYTES: usize = 4_096;
const MAX_JSON_ESCAPE_EXPANSION: usize = 6;
const MAX_WIRE_JSON_OVERHEAD_BYTES: usize = 1_024;
pub const MAX_WIRE_REQUEST_BYTES: usize = MAX_WIRE_JSON_OVERHEAD_BYTES
    + MAX_STORED_REQUEST_BYTES
    + MAX_JSON_ESCAPE_EXPANSION
        * (MAX_ACCESS_KEY_ID_BYTES + MAX_SECRET_ACCESS_KEY_BYTES + MAX_SESSION_TOKEN_BYTES)
    + 2 * MAX_CIPHERTEXT_B64_BYTES;

/// Fixed parent relay for each supported chain's RPC. The enclave can reach only
/// these TLS authorities; the chain table with RPC URLs and credential policy lives
/// in `usd8_settlement::network`, and a test pins both tables to each other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RpcRelay {
    pub chain_id: u64,
    pub authority: &'static str,
    pub port: u32,
    /// Whether this chain's RPC needs the dRPC credential. Keyless chains never
    /// receive, fetch or decrypt it.
    pub requires_drpc_key: bool,
}

pub const KMS_RELAY_AUTHORITY: &str = "kms.eu-central-1.amazonaws.com:443";
pub const KMS_RELAY_PORT: u32 = 9001;
pub const RPC_RELAYS: [RpcRelay; 2] = [
    RpcRelay {
        chain_id: 1,
        authority: "lb.drpc.org:443",
        port: 9002,
        requires_drpc_key: true,
    },
    RpcRelay {
        chain_id: 11_155_111,
        authority: "rpc.sepolia.ethpandaops.io:443",
        port: 9003,
        requires_drpc_key: false,
    },
];

/// The relay for a chain served by this release, or `None`.
pub fn rpc_relay(chain_id: u64) -> Option<&'static RpcRelay> {
    RPC_RELAYS.iter().find(|relay| relay.chain_id == chain_id)
}

/// True only for chains served by this release.
pub fn is_supported_chain(chain_id: u64) -> bool {
    rpc_relay(chain_id).is_some()
}

/// True when jobs on `chain_id` need the dRPC credential. Unsupported chains are
/// rejected elsewhere; here they conservatively report `false`.
pub fn chain_requires_drpc_key(chain_id: u64) -> bool {
    rpc_relay(chain_id).is_some_and(|relay| relay.requires_drpc_key)
}

type HmacSha256 = Hmac<Sha256>;

pub fn is_expired(launched_at_secs: i64, now_secs: i64, ttl_secs: i64) -> bool {
    ttl_secs > 0 && now_secs.saturating_sub(launched_at_secs) > ttl_secs
}

/// The worker machine's temporary AWS login. AWS replaces it every few hours.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: String,
}

impl WorkerCredentials {
    pub fn is_well_formed(&self) -> bool {
        let fits = |value: &str, max| !value.is_empty() && value.len() <= max;
        fits(&self.access_key_id, MAX_ACCESS_KEY_ID_BYTES)
            && fits(&self.secret_access_key, MAX_SECRET_ACCESS_KEY_BYTES)
            && fits(&self.session_token, MAX_SESSION_TOKEN_BYTES)
    }
}

impl std::fmt::Debug for WorkerCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JobWireRequest {
    pub schema_version: u32,
    pub stored_request: StoredRequest,
    pub region: String,
    pub credentials: WorkerCredentials,
    pub signer_ciphertext_b64: String,
    pub drpc_ciphertext_b64: String,
}

impl std::fmt::Debug for JobWireRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JobWireRequest")
            .field("schema_version", &self.schema_version)
            .field("stored_request", &self.stored_request)
            .field("region", &self.region)
            .field("credentials", &self.credentials)
            .field("ciphertexts", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum WireError {
    #[error("wire I/O failed")]
    Io,
    #[error("wire frame exceeds limit")]
    TooLarge,
    #[error("wire JSON is invalid")]
    InvalidJson,
}

/// Maps an in-enclave CONNECT request to its parent relay port. KMS is always
/// reachable; an RPC authority only for the chain of the job being processed
/// (`job_chain`), so a job can never egress to another chain's RPC.
pub fn connect_proxy_port(request: &[u8], job_chain: Option<u64>) -> Option<u32> {
    if request.len() > 4096 || !request.ends_with(b"\r\n\r\n") {
        return None;
    }
    let first_line_end = request.windows(2).position(|window| window == b"\r\n")?;
    let line = &request[..first_line_end];
    let allowed = |authority: &str| line == format!("CONNECT {authority} HTTP/1.1").as_bytes();
    if allowed(KMS_RELAY_AUTHORITY) {
        return Some(KMS_RELAY_PORT);
    }
    let relay = rpc_relay(job_chain?)?;
    allowed(relay.authority).then_some(relay.port)
}

pub async fn write_frame_async<W: tokio::io::AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_bytes: usize,
) -> Result<(), WireError> {
    use tokio::io::AsyncWriteExt;

    let bytes = serde_json::to_vec(value).map_err(|_| WireError::InvalidJson)?;
    if bytes.is_empty() || bytes.len() > max_bytes || bytes.len() > u32::MAX as usize {
        return Err(WireError::TooLarge);
    }
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|_| WireError::Io)?;
    writer.write_all(&bytes).await.map_err(|_| WireError::Io)?;
    writer.flush().await.map_err(|_| WireError::Io)
}

pub async fn read_frame_async<R: tokio::io::AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<T, WireError> {
    use tokio::io::AsyncReadExt;

    let mut length = [0u8; 4];
    reader
        .read_exact(&mut length)
        .await
        .map_err(|_| WireError::Io)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > max_bytes {
        return Err(WireError::TooLarge);
    }
    let mut bytes = vec![0u8; length];
    reader
        .read_exact(&mut bytes)
        .await
        .map_err(|_| WireError::Io)?;
    serde_json::from_slice(&bytes).map_err(|_| WireError::InvalidJson)
}

/// What the enclave sends the parent while a job runs.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EnclaveMessage {
    /// The computation is done and the signing key is needed. The login sent with the job can
    /// be hours old by now, so ask for the current one.
    NeedCredentials,
    Terminal(TerminalEnvelope),
}

/// Enclave side: gets the worker's current login from the parent.
pub async fn request_credentials<S>(stream: &mut S) -> Result<WorkerCredentials, WireError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    write_frame_async(stream, &EnclaveMessage::NeedCredentials, MAX_RESULT_BYTES).await?;
    let credentials: WorkerCredentials = read_frame_async(stream, MAX_WIRE_REQUEST_BYTES).await?;
    if !credentials.is_well_formed() {
        return Err(WireError::InvalidJson);
    }
    Ok(credentials)
}

/// Parent side: waits for the result, and sends the current login once if asked.
pub async fn read_terminal<S, E, F>(
    stream: &mut S,
    current_credentials: impl FnOnce() -> F,
) -> Result<TerminalEnvelope, E>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    E: From<WireError>,
    F: Future<Output = Result<WorkerCredentials, E>>,
{
    if let EnclaveMessage::Terminal(terminal) = read_frame_async(stream, MAX_RESULT_BYTES).await? {
        return Ok(terminal);
    }
    let credentials = current_credentials().await?;
    write_frame_async(stream, &credentials, MAX_WIRE_REQUEST_BYTES).await?;
    match read_frame_async(stream, MAX_RESULT_BYTES).await? {
        EnclaveMessage::Terminal(terminal) => Ok(terminal),
        EnclaveMessage::NeedCredentials => Err(WireError::InvalidJson.into()),
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EthereumSignature {
    pub digest: String,
    pub signer: String,
    pub signature: String,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum SigningError {
    #[error("invalid private key")]
    InvalidPrivateKey,
    #[error("digest must be 32 bytes")]
    InvalidDigest,
    #[error("unsupported recovery identifier")]
    InvalidRecoveryId,
}

pub fn ethereum_address(private_key: &[u8]) -> Result<String, SigningError> {
    use k256::ecdsa::SigningKey;
    use sha3::{Digest, Keccak256};

    let signing_key =
        SigningKey::from_slice(private_key).map_err(|_| SigningError::InvalidPrivateKey)?;
    let public_key = signing_key.verifying_key().to_sec1_point(false);
    let digest = Keccak256::digest(&public_key.as_bytes()[1..]);
    Ok(format!("0x{}", hex::encode(&digest[12..])))
}

pub fn sign_digest(private_key: &[u8], digest: &[u8]) -> Result<EthereumSignature, SigningError> {
    use k256::ecdsa::SigningKey;

    let digest: &[u8; 32] = digest.try_into().map_err(|_| SigningError::InvalidDigest)?;
    let signing_key =
        SigningKey::from_slice(private_key).map_err(|_| SigningError::InvalidPrivateKey)?;
    // RFC 6979 deterministic nonce; k256 already applies low-S normalization.
    let (mut signature, mut recovery_id) = signing_key.sign_prehash_recoverable(digest);
    let normalized = signature.normalize_s();
    if normalized != signature {
        signature = normalized;
        recovery_id =
            k256::ecdsa::RecoveryId::new(!recovery_id.is_y_odd(), recovery_id.is_x_reduced());
    }
    if recovery_id.is_x_reduced() {
        return Err(SigningError::InvalidRecoveryId);
    }
    let mut bytes = signature.to_bytes().to_vec();
    bytes.push(27 + u8::from(recovery_id.is_y_odd()));
    Ok(EthereumSignature {
        digest: format!("0x{}", hex::encode(digest)),
        signer: ethereum_address(private_key)?,
        signature: format!("0x{}", hex::encode(bytes)),
    })
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum ArtifactError {
    #[error("attested artifact is invalid")]
    Invalid,
    #[error("attested artifact bindings mismatch")]
    Mismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttestedDigestKind {
    Settlement,
    IncidentOpen,
}

pub fn extract_attested_digest(
    artifact: &serde_json::Value,
    expected: AttestedDigestKind,
) -> Result<[u8; 32], ArtifactError> {
    let object = artifact.as_object().ok_or(ArtifactError::Invalid)?;
    if object
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        != Some(match expected {
            AttestedDigestKind::Settlement => 2,
            AttestedDigestKind::IncidentOpen => 1,
        })
    {
        return Err(ArtifactError::Invalid);
    }
    let text = |name: &str| {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or(ArtifactError::Invalid)
    };
    let settlement_digest = object
        .get("settlementDigest")
        .and_then(serde_json::Value::as_str);
    let open_digest = object.get("openDigest").and_then(serde_json::Value::as_str);
    let digest = match (expected, settlement_digest, open_digest) {
        (AttestedDigestKind::Settlement, Some(digest), None) => digest,
        (AttestedDigestKind::IncidentOpen, None, Some(digest))
            if object
                .get("artifactType")
                .and_then(serde_json::Value::as_str)
                == Some("incidentOpen") =>
        {
            digest
        }
        _ => return Err(ArtifactError::Invalid),
    };
    if !digest.eq_ignore_ascii_case(text("nitroAttestedDigest")?)
        || !text("teePcrHash")?.eq_ignore_ascii_case(text("measuredTeePcrHash")?)
    {
        return Err(ArtifactError::Mismatch);
    }
    let document = text("nitroAttestationDocument")?
        .strip_prefix("0x")
        .ok_or(ArtifactError::Invalid)?;
    if document.is_empty()
        || document.len() % 2 != 0
        || !document.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ArtifactError::Invalid);
    }
    let digest = digest.strip_prefix("0x").ok_or(ArtifactError::Invalid)?;
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(digest, &mut bytes).map_err(|_| ArtifactError::Invalid)?;
    Ok(bytes)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum CanonicalRequest {
    Settlement(CanonicalSettlementRequest),
    Open(CanonicalOpenRequest),
}

/// How long a worker may live when `USD8_TEE_MAX_AGE_SECONDS` is unset.
pub const DEFAULT_JOB_TTL_SECONDS: u64 = 21_000;

/// `USD8_TEE_MAX_AGE_SECONDS` for the job API and the janitor. A shorter life than a full
/// settlement run would terminate the worker while it is still computing.
pub fn job_ttl_seconds(configured: Option<&str>) -> Result<u64, String> {
    // Parent timeout plus the machine's own service timeout margin.
    const SHORTEST: u64 = DEFAULT_JOB_TTL_SECONDS;
    let seconds = configured
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|_| "USD8_TEE_MAX_AGE_SECONDS is not an integer".to_owned())?
        .unwrap_or(DEFAULT_JOB_TTL_SECONDS);
    if !(SHORTEST..=86_400).contains(&seconds) {
        return Err(format!(
            "USD8_TEE_MAX_AGE_SECONDS must be between {SHORTEST} and 86400"
        ));
    }
    Ok(seconds)
}

pub const fn enclave_timeout_seconds(request: &CanonicalRequest) -> u64 {
    match request {
        CanonicalRequest::Settlement(_) => 18_000,
        CanonicalRequest::Open(_) => 300,
    }
}

pub const fn parent_timeout_seconds(request: &CanonicalRequest) -> u64 {
    match request {
        CanonicalRequest::Settlement(_) => 18_300,
        CanonicalRequest::Open(_) => 360,
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CanonicalSettlementRequest {
    pub chain_id: u64,
    pub incident_id: String,
    pub registry: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CanonicalOpenRequest {
    pub chain_id: u64,
    pub insured_token: String,
    pub registry: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SettlementApiRequest {
    incident_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OpenApiRequest {
    insured_token: String,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum ProtocolError {
    #[error("invalid request JSON")]
    InvalidJson,
    #[error("invalid incidentId")]
    InvalidIncidentId,
    #[error("invalid Registry address")]
    InvalidRegistry,
    #[error("invalid insured token address")]
    InvalidInsuredToken,

    #[error("request Registry does not match the configured Registry")]
    RegistryMismatch,
    #[error("job secret must contain at least 32 bytes")]
    WeakSecret,
    #[error("invalid idempotency key")]
    InvalidIdempotencyKey,
    #[error("invalid job ID")]
    InvalidJobId,
    #[error("invalid chain ID")]
    InvalidChainId,
    #[error("invalid DefiInsurance address")]
    InvalidDefiInsurance,
    #[error("invalid settlement root")]
    InvalidSettlementRoot,
}

fn validate_chain_id(chain_id: u64) -> Result<u64, ProtocolError> {
    is_supported_chain(chain_id)
        .then_some(chain_id)
        .ok_or(ProtocolError::InvalidChainId)
}

impl CanonicalRequest {
    /// The chain this job targets; part of the canonical request and job ID.
    pub const fn chain_id(&self) -> u64 {
        match self {
            Self::Settlement(request) => request.chain_id,
            Self::Open(request) => request.chain_id,
        }
    }
}

pub fn canonicalize_request(
    body: &[u8],
    configured_chain_id: u64,
    configured_registry: &str,
) -> Result<CanonicalRequest, ProtocolError> {
    let request: SettlementApiRequest =
        serde_json::from_slice(body).map_err(|_| ProtocolError::InvalidJson)?;
    validate_incident_id(&request.incident_id)?;
    Ok(CanonicalRequest::Settlement(CanonicalSettlementRequest {
        chain_id: validate_chain_id(configured_chain_id)?,
        incident_id: request.incident_id,
        registry: normalize_registry(configured_registry)?,
    }))
}

pub fn canonicalize_open_request(
    body: &[u8],
    configured_chain_id: u64,
    configured_registry: &str,
) -> Result<CanonicalRequest, ProtocolError> {
    let request: OpenApiRequest =
        serde_json::from_slice(body).map_err(|_| ProtocolError::InvalidJson)?;
    let insured_token = normalize_address(&request.insured_token)
        .map_err(|_| ProtocolError::InvalidInsuredToken)?;
    Ok(CanonicalRequest::Open(CanonicalOpenRequest {
        chain_id: validate_chain_id(configured_chain_id)?,
        insured_token,
        registry: normalize_registry(configured_registry)?,
    }))
}

fn validate_incident_id(value: &str) -> Result<(), ProtocolError> {
    if value.is_empty()
        || (value.len() > 1 && value.starts_with('0'))
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || value.len() > MAX_UINT256.len()
        || (value.len() == MAX_UINT256.len() && value > MAX_UINT256)
    {
        return Err(ProtocolError::InvalidIncidentId);
    }
    Ok(())
}

fn normalize_address(value: &str) -> Result<String, ProtocolError> {
    let Some(hex) = value.strip_prefix("0x") else {
        return Err(ProtocolError::InvalidRegistry);
    };
    if hex.len() != 40 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ProtocolError::InvalidRegistry);
    }
    if hex.bytes().all(|byte| byte == b'0') {
        return Err(ProtocolError::InvalidRegistry);
    }
    Ok(format!("0x{}", hex.to_ascii_lowercase()))
}

fn normalize_registry(value: &str) -> Result<String, ProtocolError> {
    normalize_address(value).map_err(|_| ProtocolError::InvalidRegistry)
}

/// Registry-scoped incident numbers identify the canonical protocol work.
/// A module supplied by a caller (or an uploaded artifact) is not authoritative.
pub fn canonical_work_id(
    request: &CanonicalRequest,
    configured_module: &str,
) -> Result<String, ServiceError> {
    let mut hash = Sha256::new();
    hash.update(b"USD8_CANONICAL_WORK_V1\0");
    if !is_supported_chain(request.chain_id()) {
        return Err(ServiceError::InvalidRequest);
    }
    hash.update(request.chain_id().to_be_bytes());
    hash.update(
        normalize_address(configured_module)
            .map_err(|_| ServiceError::InvalidRequest)?
            .as_bytes(),
    );
    hash.update(serde_json::to_vec(request).map_err(|_| ServiceError::InvalidRequest)?);
    Ok(hex::encode(hash.finalize()))
}

/// Request header that carries [`upload_token`].
pub const UPLOAD_TOKEN_HEADER: &str = "x-usd8-upload-token";
/// The link is used at once, so it can be short-lived.
const UPLOAD_LINK_TTL_SECONDS: u64 = 300;

fn upload_mac(secret: &[u8], job_id: &str) -> Result<HmacSha256, ProtocolError> {
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| ProtocolError::WeakSecret)?;
    mac.update(UPLOAD_TOKEN_DOMAIN);
    mac.update(job_id.as_bytes());
    Ok(mac)
}

/// Lets the worker of exactly this job ask for the link that stores its result. Unlike a link,
/// it does not depend on an AWS login that may expire during the run.
pub fn upload_token(secret: &[u8], job_id: &str) -> Result<String, ProtocolError> {
    Ok(hex::encode(
        upload_mac(secret, job_id)?.finalize().into_bytes(),
    ))
}

pub fn derive_job_id(
    secret: &[u8],
    idempotency_key: &str,
    request: &CanonicalRequest,
) -> Result<String, ProtocolError> {
    if secret.len() < 32 {
        return Err(ProtocolError::WeakSecret);
    }
    if idempotency_key.is_empty()
        || idempotency_key.len() > 128
        || !idempotency_key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._:".contains(&byte))
    {
        return Err(ProtocolError::InvalidIdempotencyKey);
    }
    let canonical = serde_json::to_vec(request).map_err(|_| ProtocolError::InvalidJson)?;
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| ProtocolError::WeakSecret)?;
    mac.update(JOB_ID_DOMAIN);
    mac.update(idempotency_key.as_bytes());
    mac.update(&[0]);
    mac.update(&canonical);
    let opaque = mac.finalize().into_bytes();
    let commitment = request_commitment(&canonical);
    Ok(format!(
        "{}{}",
        hex::encode(&opaque[..16]),
        hex::encode(commitment)
    ))
}

fn request_commitment(canonical_request: &[u8]) -> [u8; 16] {
    let mut hash = Sha256::new();
    hash.update(REQUEST_COMMITMENT_DOMAIN);
    hash.update(canonical_request);
    let digest = hash.finalize();
    let mut commitment = [0_u8; 16];
    commitment.copy_from_slice(&digest[..16]);
    commitment
}

pub fn verify_job_request_binding(
    job_id: &str,
    request: &CanonicalRequest,
) -> Result<(), ProtocolError> {
    JobPaths::new(job_id)?;
    let canonical = serde_json::to_vec(request).map_err(|_| ProtocolError::InvalidJson)?;
    let expected = request_commitment(&canonical);
    let encoded = hex::decode(job_id).map_err(|_| ProtocolError::InvalidJobId)?;
    if encoded[16..] != expected {
        return Err(ProtocolError::InvalidJobId);
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobPaths {
    pub request: String,
    pub terminal: String,
}

impl JobPaths {
    pub fn new(job_id: &str) -> Result<Self, ProtocolError> {
        if job_id.len() != 64
            || !job_id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(ProtocolError::InvalidJobId);
        }
        Ok(Self {
            request: format!("requests/{job_id}.json"),
            terminal: format!("terminal/{job_id}.json"),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettlementLocator {
    pub chain_id: u64,
    pub registry: String,
    pub defi_insurance: String,
    pub incident_id: String,
    pub root: String,
}

impl SettlementLocator {
    pub fn new(
        chain_id: u64,
        registry: &str,
        defi_insurance: &str,
        incident_id: &str,
        root: &str,
    ) -> Result<Self, ProtocolError> {
        if chain_id == 0 {
            return Err(ProtocolError::InvalidChainId);
        }
        validate_incident_id(incident_id)?;
        let registry = normalize_registry(registry)?;
        let defi_insurance =
            normalize_address(defi_insurance).map_err(|_| ProtocolError::InvalidDefiInsurance)?;
        let root_hex = root
            .strip_prefix("0x")
            .ok_or(ProtocolError::InvalidSettlementRoot)?;
        if root_hex.len() != 64
            || !root_hex.bytes().all(|byte| byte.is_ascii_hexdigit())
            || root_hex.bytes().all(|byte| byte == b'0')
        {
            return Err(ProtocolError::InvalidSettlementRoot);
        }
        Ok(Self {
            chain_id,
            registry,
            defi_insurance,
            incident_id: incident_id.to_owned(),
            root: format!("0x{}", root_hex.to_ascii_lowercase()),
        })
    }

    pub fn key(&self) -> String {
        format!(
            "settlements/v2/{}/{}/{}/{}/{}.json",
            self.chain_id, self.registry, self.defi_insurance, self.incident_id, self.root
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchTemplate {
    region: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerCapabilities {
    pub request_get_url: String,
    pub signer_get_url: String,
    pub drpc_get_url: String,
    /// Where the finished job gets the link for its result, and the secret that proves
    /// which job is asking.
    pub upload_link_url: String,
    pub upload_token: String,
}

impl LaunchTemplate {
    pub fn new(region: impl Into<String>) -> Result<Self, ServiceError> {
        let region = region.into();
        if !valid_dns_label(&region, 3, 32) {
            return Err(ServiceError::InvalidRequest);
        }
        Ok(Self { region })
    }

    pub fn user_data(
        &self,
        job_id: &str,
        capabilities: &WorkerCapabilities,
    ) -> Result<String, ServiceError> {
        JobPaths::new(job_id).map_err(|_| ServiceError::InvalidRequest)?;
        let request_path = format!("/requests/{job_id}.json");
        if !valid_capability_url(&capabilities.request_get_url)
            || !valid_capability_url(&capabilities.signer_get_url)
            || !(capabilities.drpc_get_url.is_empty()
                || valid_capability_url(&capabilities.drpc_get_url))
            || !capabilities.request_get_url.contains(&request_path)
            || !valid_capability_url(&capabilities.upload_link_url)
            || !capabilities
                .upload_link_url
                .ends_with(&format!("/jobs/{job_id}"))
            || !valid_upload_token(&capabilities.upload_token)
        {
            return Err(ServiceError::InvalidRequest);
        }
        let script = format!(
            "#!/bin/bash\nset -euo pipefail\numask 077\ninstall -d -m 0700 /run/usd8\ncat > /run/usd8/job.env <<'USD8_JOB_ENV'\nUSD8_JOB_ID={job_id}\nAWS_REGION={}\nUSD8_REQUEST_GET_URL_HEX={}\nUSD8_SIGNER_GET_URL_HEX={}\nUSD8_DRPC_GET_URL_HEX={}\nUSD8_UPLOAD_LINK_URL_HEX={}\nUSD8_UPLOAD_TOKEN={}\nUSD8_JOB_ENV\nchmod 0600 /run/usd8/job.env\nsystemctl start usd8-tee-job.service\n",
            self.region,
            hex::encode(&capabilities.request_get_url),
            hex::encode(&capabilities.signer_get_url),
            hex::encode(&capabilities.drpc_get_url),
            hex::encode(&capabilities.upload_link_url),
            capabilities.upload_token,
        );
        if script.len() > 16 * 1024 {
            return Err(ServiceError::InvalidRequest);
        }
        Ok(script)
    }
}

fn valid_upload_token(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_capability_url(value: &str) -> bool {
    value.len() <= 4096
        && value.starts_with("https://")
        && !value.bytes().any(|byte| byte.is_ascii_control())
}

fn valid_dns_label(value: &str, min: usize, max: usize) -> bool {
    value.len() >= min
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub chain_id: u64,
    pub registry: String,
    pub defi_insurance: String,
    pub job_secret: Vec<u8>,
    pub max_result_bytes: usize,
    pub max_inline_result_bytes: usize,
    pub result_url_ttl_seconds: u64,
    pub job_ttl_seconds: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CreateOutcome {
    Created,
    Exists(Vec<u8>),
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ServiceError {
    #[error("invalid request")]
    InvalidRequest,
    #[error("job not found")]
    NotFound,
    #[error("settlement is not eligible at the finalized head")]
    SettlementNotEligible,
    #[error("global worker budget exhausted")]
    AdmissionLimited,
    #[error("service unavailable")]
    Unavailable,
    #[error("request write unavailable")]
    RequestWriteUnavailable,
    #[error("request read unavailable")]
    RequestReadUnavailable,
    #[error("request read denied")]
    RequestReadDenied,
    #[error("request read denied: {0}")]
    RequestReadDeniedDetail(String),
    #[error("request read denied by identity policy")]
    RequestReadIdentityDenied,
    #[error("request read explicitly denied")]
    RequestReadExplicitDenied,
    #[error("worker capabilities unavailable")]
    CapabilitiesUnavailable,
    #[error("worker launch unavailable")]
    LaunchUnavailable,
    #[error("worker launch unavailable: {0}")]
    LaunchUnavailableDetail(String),
    #[error("stored job state is invalid")]
    InvalidStoredResult,
}

/// An opaque storage revision returned atomically with the bytes (S3 ETag).
#[derive(Clone, Debug)]
pub struct VersionedObject {
    pub bytes: Vec<u8>,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkAttempt {
    generation: u64,
    stored: StoredRequest,
    launch_retry_at: u64,
    launched: bool,
    completed: bool,
    /// Proven capacity rejection before launch, never an ambiguous launch error.
    /// Missing in legacy records: conservatively keep their immutable deadline.
    #[serde(default)]
    admission_denied: bool,
}

#[async_trait]
pub trait JobStore: Send + Sync {
    /// Fail closed unless the backend provides real conditional atomic writes.
    async fn get_versioned(
        &self,
        _key: &str,
        _max_bytes: usize,
    ) -> Result<Option<VersionedObject>, ServiceError> {
        Err(ServiceError::Unavailable)
    }
    /// None means create-only; Some means replace only the exact read revision.
    /// Return false on contention, never perform a read-then-unconditional-put.
    async fn compare_exchange(
        &self,
        _key: &str,
        _revision: Option<&str>,
        _value: &[u8],
    ) -> Result<bool, ServiceError> {
        Err(ServiceError::Unavailable)
    }
    async fn create(&self, key: &str, value: &[u8]) -> Result<CreateOutcome, ServiceError>;
    async fn get(&self, key: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, ServiceError>;
    async fn download_url(&self, key: &str, ttl_seconds: u64) -> Result<String, ServiceError>;
    /// A link that can create this one object and never replace it.
    async fn upload_url(&self, _key: &str, _ttl_seconds: u64) -> Result<String, ServiceError> {
        Err(ServiceError::Unavailable)
    }
}

#[async_trait]
pub trait InstanceLauncher: Send + Sync {
    /// Cheap authoritative admission, before any new attempt or paid reservation.
    /// Active/completed work reconnects without running this precheck again.
    async fn precheck(&self, request: &CanonicalRequest) -> Result<(), ServiceError> {
        if matches!(request, CanonicalRequest::Open(_)) {
            Ok(())
        } else {
            Err(ServiceError::Unavailable)
        }
    }
    /// True only for positively observed terminated instances of this exact job.
    /// Missing instances or API errors must NOT free a potentially billable slot.
    async fn is_terminated(&self, _job_id: &str) -> Result<bool, ServiceError> {
        Ok(false)
    }
    /// Reclaim only with trusted evidence fenced against all delayed launches.
    /// Production may prove absence using a configured complete-inventory bound.
    async fn can_release_reservation(
        &self,
        job_id: &str,
        launch_until: u64,
        now: u64,
    ) -> Result<bool, ServiceError> {
        if now <= launch_until.saturating_add(900) {
            return Ok(false);
        }
        self.is_terminated(job_id).await
    }
    /// Production implementations must check the deadline again immediately
    /// before RunInstances, after preparing immutable capabilities.
    async fn launch_before(&self, job_id: &str, _deadline: u64) -> Result<(), ServiceError> {
        self.launch(job_id).await
    }
    /// Must use `job_id` as EC2 RunInstances.ClientToken so retries cannot launch duplicates.
    async fn launch(&self, job_id: &str) -> Result<(), ServiceError>;
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredRequest {
    pub schema_version: u32,
    pub job_id: String,
    pub request: CanonicalRequest,
    pub created_at: u64,
    pub expires_at: u64,
}

pub fn stored_request_is_live(request: &StoredRequest, now: u64) -> bool {
    request.schema_version == STORED_REQUEST_SCHEMA_VERSION
        && request.created_at < request.expires_at
        && now <= request.expires_at
        && JobPaths::new(&request.job_id).is_ok()
        && verify_job_request_binding(&request.job_id, &request.request).is_ok()
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOutcome {
    pub accepted: bool,
    pub job_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UploadLink {
    pub upload_url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PollOutcome {
    pub job_id: String,
    pub status: String,
    /// Structural validation only; clients must verify signature and attestation.
    pub api_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download: Option<ResultDownload>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultDownload {
    pub url: String,
    pub sha256: String,
    pub bytes: usize,
    pub expires_in_seconds: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TerminalEnvelope {
    pub schema_version: u32,
    pub job_id: String,
    pub status: TerminalStatus,
    pub payload: serde_json::Value,
}

impl TerminalEnvelope {
    pub fn completed(job_id: &str, payload: serde_json::Value) -> Self {
        Self {
            schema_version: 1,
            job_id: job_id.to_owned(),
            status: TerminalStatus::Completed,
            payload,
        }
    }

    pub fn failed(job_id: &str, code: &str) -> Self {
        Self {
            schema_version: 1,
            job_id: job_id.to_owned(),
            status: TerminalStatus::Failed,
            payload: serde_json::json!({ "code": code }),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalStatus {
    Completed,
    Failed,
}

/// Worker side: asks the job API for a fresh link that stores this job's result.
#[cfg(feature = "parent")]
pub async fn request_upload_link(
    client: &reqwest::Client,
    link_url: &str,
    token: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let response = client
        .get(link_url)
        .header(UPLOAD_TOKEN_HEADER, token)
        .send()
        .await?
        .error_for_status()?;
    let link: UploadLink = serde_json::from_slice(&response.bytes().await?)?;
    Ok(link.upload_url)
}

/// Longest time for one HTTP call of the worker.
pub const PARENT_HTTP_TIMEOUT_SECONDS: u64 = 60;
/// Pauses between the attempts to store a result.
pub const STORE_RESULT_WAITS_SECONDS: [u64; 5] = [5, 15, 30, 60, 120];

/// Stores the result. Each attempt uses a new link, and `waits` are the pauses between
/// attempts, so a short outage does not cost hours of computation.
#[cfg(feature = "parent")]
pub async fn store_result(
    client: &reqwest::Client,
    link_url: &str,
    token: &str,
    terminal: &TerminalEnvelope,
    waits: &[std::time::Duration],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let body = serde_json::to_vec(terminal)?;
    let attempt = || async {
        let url = request_upload_link(client, link_url, token).await?;
        let response = client
            .put(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::IF_NONE_MATCH, "*")
            .body(body.clone())
            .send()
            .await?;
        // Already stored, for example by an attempt whose answer was lost.
        if response.status() != reqwest::StatusCode::PRECONDITION_FAILED {
            response.error_for_status()?;
        }
        Ok(())
    };
    let mut outcome = attempt().await;
    for wait in waits {
        if outcome.is_ok() {
            break;
        }
        tokio::time::sleep(*wait).await;
        outcome = attempt().await;
    }
    outcome
}

/// Marks a settlement computed outside the enclave and signed by the authorized backup signer.
pub const BACKUP_SETTLEMENT_FIELD: &str = "backupSettlement";

/// A backup settlement has no enclave evidence and must not pretend to. Serving it rests on
/// the same proof as any other result: the completion verifier checks its signer on-chain.
fn backup_settlement_digest(artifact: &serde_json::Value) -> Result<[u8; 32], ArtifactError> {
    let claims_enclave = [
        "nitroAttestationDocument",
        "nitroAttestedDigest",
        "measuredTeePcrHash",
    ]
    .iter()
    .any(|field| artifact.get(field).is_some());
    if claims_enclave || artifact.get("schemaVersion") != Some(&2.into()) {
        return Err(ArtifactError::Invalid);
    }
    let digest = artifact
        .get("settlementDigest")
        .and_then(serde_json::Value::as_str)
        .and_then(|digest| digest.strip_prefix("0x"))
        .ok_or(ArtifactError::Invalid)?;
    let mut bytes = [0u8; 32];
    hex::decode_to_slice(digest, &mut bytes).map_err(|_| ArtifactError::Invalid)?;
    Ok(bytes)
}

/// Packs a backup settlement exactly as the settlement route serves it. Returns the storage
/// key and the file. `job_nonce` only has to be unique; the rest of the ID binds the request.
pub fn backup_settlement_terminal(
    mut artifact: serde_json::Value,
    signer: &str,
    signature: &str,
    job_nonce: [u8; 16],
) -> Result<(String, TerminalEnvelope), ServiceError> {
    let text = |name: &str| {
        artifact
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or(ServiceError::InvalidStoredResult)
    };
    let (registry, digest) = (text("registry")?, text("settlementDigest")?);
    let request = CanonicalRequest::Settlement(CanonicalSettlementRequest {
        chain_id: artifact
            .get("chainId")
            .and_then(serde_json::Value::as_u64)
            .ok_or(ServiceError::InvalidStoredResult)?,
        incident_id: text("incidentId")?,
        registry: normalize_registry(&registry).map_err(|_| ServiceError::InvalidStoredResult)?,
    });
    let canonical = serde_json::to_vec(&request).map_err(|_| ServiceError::InvalidStoredResult)?;
    let job_id = format!(
        "{}{}",
        hex::encode(job_nonce),
        hex::encode(request_commitment(&canonical))
    );
    artifact
        .as_object_mut()
        .ok_or(ServiceError::InvalidStoredResult)?
        .insert(BACKUP_SETTLEMENT_FIELD.to_owned(), true.into());
    let terminal = TerminalEnvelope::completed(
        &job_id,
        serde_json::json!({
            "artifact": artifact, "digest": digest, "signer": signer, "signature": signature,
        }),
    );
    let locator = settlement_locator_from_terminal(&terminal, &registry)?
        .ok_or(ServiceError::InvalidStoredResult)?;
    Ok((locator.key(), terminal))
}

fn settlement_locator_from_terminal(
    terminal: &TerminalEnvelope,
    configured_registry: &str,
) -> Result<Option<SettlementLocator>, ServiceError> {
    if terminal.status != TerminalStatus::Completed {
        return Ok(None);
    }
    let Some(artifact) = terminal.payload.get("artifact") else {
        return Ok(None);
    };
    if artifact.get("root").is_none() {
        return Ok(None);
    }
    let attested_digest = if artifact.get(BACKUP_SETTLEMENT_FIELD) == Some(&true.into()) {
        backup_settlement_digest(artifact)
    } else {
        extract_attested_digest(artifact, AttestedDigestKind::Settlement)
    }
    .map_err(|_| ServiceError::InvalidStoredResult)?;
    let payload_digest = terminal
        .payload
        .get("digest")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.strip_prefix("0x"))
        .ok_or(ServiceError::InvalidStoredResult)?;
    let mut payload_digest_bytes = [0u8; 32];
    hex::decode_to_slice(payload_digest, &mut payload_digest_bytes)
        .map_err(|_| ServiceError::InvalidStoredResult)?;
    if payload_digest_bytes != attested_digest {
        return Err(ServiceError::InvalidStoredResult);
    }
    let signature = terminal
        .payload
        .get("signature")
        .and_then(serde_json::Value::as_str)
        .and_then(|value| value.strip_prefix("0x"))
        .ok_or(ServiceError::InvalidStoredResult)?;
    if signature.len() != 130 || !signature.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ServiceError::InvalidStoredResult);
    }
    let signer = terminal
        .payload
        .get("signer")
        .and_then(serde_json::Value::as_str)
        .ok_or(ServiceError::InvalidStoredResult)?;
    normalize_address(signer).map_err(|_| ServiceError::InvalidStoredResult)?;

    let chain_id = artifact
        .get("chainId")
        .and_then(serde_json::Value::as_u64)
        .ok_or(ServiceError::InvalidStoredResult)?;
    let registry = artifact
        .get("registry")
        .and_then(serde_json::Value::as_str)
        .ok_or(ServiceError::InvalidStoredResult)?;
    let defi_insurance = artifact
        .get("defiInsurance")
        .and_then(serde_json::Value::as_str)
        .ok_or(ServiceError::InvalidStoredResult)?;
    let incident_id = artifact
        .get("incidentId")
        .and_then(serde_json::Value::as_str)
        .ok_or(ServiceError::InvalidStoredResult)?;
    let root = artifact
        .get("root")
        .and_then(serde_json::Value::as_str)
        .ok_or(ServiceError::InvalidStoredResult)?;
    let locator = SettlementLocator::new(chain_id, registry, defi_insurance, incident_id, root)
        .map_err(|_| ServiceError::InvalidStoredResult)?;
    let configured_registry =
        normalize_registry(configured_registry).map_err(|_| ServiceError::InvalidRequest)?;
    if locator.registry != configured_registry {
        return Err(ServiceError::InvalidStoredResult);
    }
    Ok(Some(locator))
}

/// Both limits are global per job bucket, not per Lambda process or caller.
#[derive(Clone, Copy, Debug)]
pub struct AdmissionPolicy {
    /// Zero selects cost-only admission; positive limits require fenced EC2 proof.
    pub max_active_workers: usize,
    pub max_starts_per_hour: usize,
}
impl Default for AdmissionPolicy {
    fn default() -> Self {
        Self {
            max_active_workers: 0,
            max_starts_per_hour: 16,
        }
    }
}

const ADMISSION_KEY: &str = "control/admission/v1.json";
const MAX_CONTROL_BYTES: usize = 524_288;
// Two windows cover conservative retention of timestamp-less legacy slots.
const MAX_RESERVATIONS: usize = 2048;

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AdmissionLedger {
    reservations: Vec<WorkerReservation>,
    starts: Vec<u64>,
    #[serde(default)]
    observed_at: u64,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkerReservation {
    job_id: String,
    launch_until: u64,
    // Legacy reservations predate this field; their launch deadline is a
    // conservative upper bound on the accounting timestamp.
    #[serde(default)]
    started_at: Option<u64>,
}

/// Independent control-plane verification seam. Return InvalidStoredResult for
/// a definitively invalid candidate; transient RPC/storage failures must return
/// Unavailable (or a transport error), never a permanent invalid verdict.
#[async_trait]
pub trait CompletionVerifier: Send + Sync {
    async fn verify(
        &self,
        request: &CanonicalRequest,
        terminal: &TerminalEnvelope,
    ) -> Result<(), ServiceError>;
}

pub struct App<S, L> {
    config: AppConfig,
    store: Arc<S>,
    launcher: Arc<L>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    admission: AdmissionPolicy,
    completion_verifier: Option<Arc<dyn CompletionVerifier>>,
}

impl<S: JobStore, L: InstanceLauncher> App<S, L> {
    pub fn new(config: AppConfig, store: Arc<S>, launcher: Arc<L>) -> Result<Self, ServiceError> {
        normalize_registry(&config.registry).map_err(|_| ServiceError::InvalidRequest)?;
        normalize_address(&config.defi_insurance).map_err(|_| ServiceError::InvalidRequest)?;
        if config.job_secret.len() < 32
            || config.max_result_bytes == 0
            || config.max_inline_result_bytes == 0
            || config.max_inline_result_bytes > config.max_result_bytes
            || !(1..=3600).contains(&config.result_url_ttl_seconds)
            || !(300..=86_400).contains(&config.job_ttl_seconds)
        {
            return Err(ServiceError::InvalidRequest);
        }
        Ok(Self {
            config,
            store,
            launcher,
            admission: AdmissionPolicy::default(),
            completion_verifier: None,
            clock: Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|t| t.as_secs())
                    .unwrap_or(0)
            }),
        })
    }

    pub fn with_completion_verifier(mut self, verifier: Arc<dyn CompletionVerifier>) -> Self {
        self.completion_verifier = Some(verifier);
        self
    }

    pub fn with_admission_policy(mut self, policy: AdmissionPolicy) -> Result<Self, ServiceError> {
        if policy.max_active_workers > 128 || !(1..=1024).contains(&policy.max_starts_per_hour) {
            return Err(ServiceError::InvalidRequest);
        }
        self.admission = policy;
        Ok(self)
    }

    async fn reserve_worker(&self, job_id: &str, launch_until: u64) -> Result<(), ServiceError> {
        for _ in 0..16 {
            let current = self
                .store
                .get_versioned(ADMISSION_KEY, MAX_CONTROL_BYTES)
                .await?;
            let mut ledger: AdmissionLedger = match &current {
                Some(value) => serde_json::from_slice(&value.bytes)
                    .map_err(|_| ServiceError::InvalidStoredResult)?,
                None => AdmissionLedger::default(),
            };
            if ledger.reservations.len() > MAX_RESERVATIONS || ledger.starts.len() > 1024 {
                return Err(ServiceError::InvalidStoredResult);
            }
            let now = (self.clock)();
            // A rollback must not revive an attempt whose charge was pruned.
            if now == 0
                || now < ledger.observed_at
                || ledger.starts.iter().any(|started| *started > now)
            {
                return Err(ServiceError::Unavailable);
            }
            ledger.observed_at = now;
            if let Some(slot) = ledger
                .reservations
                .iter()
                .find(|slot| slot.job_id == job_id)
            {
                return if slot.launch_until == launch_until {
                    Ok(())
                } else {
                    Err(ServiceError::InvalidStoredResult)
                };
            }
            let mut retained = Vec::new();
            for slot in ledger.reservations {
                if JobPaths::new(&slot.job_id).is_err() {
                    return Err(ServiceError::InvalidStoredResult);
                }
                // Errors/unknown inventory retain this slot, without discarding
                // already-proven cleanup for other reservations.
                let released = if self.admission.max_active_workers == 0 {
                    // This is cost-accounting retention, not proof of EC2 absence.
                    let retain_until = slot
                        .started_at
                        .unwrap_or(slot.launch_until)
                        .saturating_add(3600)
                        .max(slot.launch_until.saturating_add(900));
                    now > retain_until
                } else {
                    matches!(
                        self.launcher
                            .can_release_reservation(&slot.job_id, slot.launch_until, now)
                            .await,
                        Ok(true)
                    )
                };
                if !released {
                    retained.push(slot);
                }
            }
            ledger.reservations = retained;
            ledger.starts.retain(|started| {
                now.checked_sub(*started)
                    .is_none_or(|elapsed| elapsed <= 3600)
            });
            let denied = (self.admission.max_active_workers > 0
                && ledger.reservations.len() >= self.admission.max_active_workers)
                || ledger.starts.len() >= self.admission.max_starts_per_hour
                || ledger.reservations.len() >= MAX_RESERVATIONS;
            if !denied {
                ledger.starts.push(now);
                ledger.reservations.push(WorkerReservation {
                    job_id: job_id.into(),
                    launch_until,
                    started_at: Some(now),
                });
            }
            // Commit proof-driven cleanup even when this request is rate-limited.
            // CAS loss rereads the entire ledger; never overwrite a concurrent
            // reservation, and never refund a still-in-window hourly charge.
            let bytes = serde_json::to_vec(&ledger).map_err(|_| ServiceError::Unavailable)?;
            if self
                .store
                .compare_exchange(
                    ADMISSION_KEY,
                    current.as_ref().map(|v| v.revision.as_str()),
                    &bytes,
                )
                .await?
            {
                return if denied {
                    Err(ServiceError::AdmissionLimited)
                } else {
                    Ok(())
                };
            }
        }
        Err(ServiceError::Unavailable)
    }

    /// Inject a trusted clock for deterministic lease tests, never from API input.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub async fn submit(
        &self,
        idempotency_key: &str,
        body: &[u8],
    ) -> Result<SubmitOutcome, ServiceError> {
        let request = canonicalize_request(body, self.config.chain_id, &self.config.registry)
            .map_err(|_| ServiceError::InvalidRequest)?;
        // Validate the legacy retry header, but never use it as settlement identity.
        derive_job_id(&self.config.job_secret, idempotency_key, &request)
            .map_err(|_| ServiceError::InvalidRequest)?;
        let work_key = canonical_work_id(&request, &self.config.defi_insurance)?;
        self.submit_canonical(&work_key, request).await
    }

    pub async fn submit_open(
        &self,
        idempotency_key: &str,
        body: &[u8],
    ) -> Result<SubmitOutcome, ServiceError> {
        let request = canonicalize_open_request(body, self.config.chain_id, &self.config.registry)
            .map_err(|_| ServiceError::InvalidRequest)?;
        derive_job_id(&self.config.job_secret, idempotency_key, &request)
            .map_err(|_| ServiceError::InvalidRequest)?;
        let mut hash = Sha256::new();
        hash.update(canonical_work_id(&request, &self.config.defi_insurance)?.as_bytes());
        hash.update(idempotency_key.as_bytes());
        self.submit_canonical(&hex::encode(hash.finalize()), request)
            .await
    }

    async fn submit_canonical(
        &self,
        work_id: &str,
        request: CanonicalRequest,
    ) -> Result<SubmitOutcome, ServiceError> {
        let work_key = format!("control/work/{work_id}.json");
        for _ in 0..16 {
            let now = (self.clock)();
            if now == 0 {
                return Err(ServiceError::Unavailable);
            }
            let current = self
                .store
                .get_versioned(&work_key, MAX_STORED_REQUEST_BYTES)
                .await?;
            let mut generation = 0;
            let mut resume = None;
            if let Some(current) = &current {
                let mut state: WorkAttempt = serde_json::from_slice(&current.bytes)
                    .map_err(|_| ServiceError::InvalidStoredResult)?;
                if state.stored.request != request
                    || !stored_request_is_live(&state.stored, state.stored.created_at)
                    || (state.admission_denied && (state.launched || state.completed))
                {
                    return Err(ServiceError::InvalidStoredResult);
                }
                let job_id = state.stored.job_id.clone();
                let paths =
                    JobPaths::new(&job_id).map_err(|_| ServiceError::InvalidStoredResult)?;
                let candidate_bytes = self.completion_bytes(&paths).await;
                let (terminal, mut invalid_completion) = match candidate_bytes.clone() {
                    Ok(Some(bytes)) => match self.parse_terminal(&bytes, Some(&job_id)) {
                        Ok(terminal) => (Some(terminal), false),
                        Err(ServiceError::InvalidStoredResult) => (None, true),
                        Err(error) => return Err(error),
                    },
                    Ok(None) => (None, false),
                    Err(ServiceError::InvalidStoredResult) => (None, true),
                    Err(error) => return Err(error),
                };
                let mut verified_completion = state.completed;
                if !state.completed
                    && let Some(terminal) = terminal
                        .as_ref()
                        .filter(|t| t.status == TerminalStatus::Completed)
                {
                    match self.verify_completion(&state.stored, terminal).await {
                        Ok(()) => verified_completion = true,
                        Err(ServiceError::InvalidStoredResult) => invalid_completion = true,
                        Err(error) => return Err(error),
                    }
                }
                if verified_completion {
                    let terminal = terminal.as_ref().ok_or(ServiceError::InvalidStoredResult)?;
                    self.verify_completion(&state.stored, terminal).await?;
                    let bytes = candidate_bytes?.ok_or(ServiceError::InvalidStoredResult)?;
                    self.retain_completion(&state.stored, &bytes).await?;
                    if !state.completed {
                        state.completed = true;
                        if !self
                            .store
                            .compare_exchange(
                                &work_key,
                                Some(&current.revision),
                                &serde_json::to_vec(&state)
                                    .map_err(|_| ServiceError::Unavailable)?,
                            )
                            .await?
                        {
                            continue;
                        }
                    }
                    self.publish_settlement(&state.stored, &bytes, terminal)
                        .await?;
                    return Ok(SubmitOutcome {
                        accepted: true,
                        job_id,
                    });
                }
                if state.admission_denied
                    || (terminal.is_some() && !invalid_completion)
                    || now > state.stored.expires_at
                {
                    generation = state
                        .generation
                        .checked_add(1)
                        .ok_or(ServiceError::Unavailable)?;
                } else if !invalid_completion
                    && !state.launched
                    && now >= state.launch_retry_at
                    && now < state.stored.created_at.saturating_add(120)
                {
                    state.launch_retry_at = now.saturating_add(60);
                    resume = Some(state);
                } else {
                    return Ok(SubmitOutcome {
                        accepted: true,
                        job_id,
                    });
                }
            }
            self.launcher.precheck(&request).await?;
            let state = match resume {
                Some(state) => state,
                None => {
                    let job_id = derive_job_id(
                        &self.config.job_secret,
                        &format!("{work_id}:{generation}"),
                        &request,
                    )
                    .map_err(|_| ServiceError::InvalidRequest)?;
                    WorkAttempt {
                        generation,
                        stored: StoredRequest {
                            schema_version: STORED_REQUEST_SCHEMA_VERSION,
                            job_id,
                            request: request.clone(),
                            created_at: now,
                            expires_at: now.saturating_add(self.config.job_ttl_seconds),
                        },
                        launch_retry_at: now.saturating_add(60),
                        launched: false,
                        completed: false,
                        admission_denied: false,
                    }
                }
            };
            let bytes = serde_json::to_vec(&state).map_err(|_| ServiceError::InvalidRequest)?;
            if !self
                .store
                .compare_exchange(
                    &work_key,
                    current.as_ref().map(|v| v.revision.as_str()),
                    &bytes,
                )
                .await?
            {
                continue;
            }
            let job_id = state.stored.job_id.clone();
            let paths = JobPaths::new(&job_id).map_err(|_| ServiceError::InvalidRequest)?;
            let request_bytes =
                serde_json::to_vec(&state.stored).map_err(|_| ServiceError::InvalidRequest)?;
            match self.store.create(&paths.request, &request_bytes).await? {
                CreateOutcome::Created => (),
                CreateOutcome::Exists(existing) if existing == request_bytes => (),
                _ => return Err(ServiceError::InvalidStoredResult),
            }
            // Recheck the generation/launch lease after I/O. A stale invocation
            // cannot mark a replacement generation launched or complete.
            if let Some(owned) = self
                .store
                .get_versioned(&work_key, MAX_STORED_REQUEST_BYTES)
                .await?
                && owned.bytes == bytes
                && (self.clock)() < state.stored.created_at.saturating_add(120)
            {
                if let Err(error) = self
                    .reserve_worker(&job_id, state.stored.created_at.saturating_add(120))
                    .await
                {
                    if error == ServiceError::AdmissionLimited {
                        // No reservation or launch was made. A retry may select a
                        // new generation immediately, with fresh immutable times.
                        // CAS prevents a delayed denial from overwriting a newer
                        // owner that may already have reserved/launched this job.
                        let mut denied = state.clone();
                        denied.admission_denied = true;
                        self.store
                            .compare_exchange(
                                &work_key,
                                Some(&owned.revision),
                                &serde_json::to_vec(&denied)
                                    .map_err(|_| ServiceError::Unavailable)?,
                            )
                            .await?;
                    }
                    // Storage/launch uncertainty must never become permission
                    // to rotate the token or extend an existing launch deadline.
                    return Err(error);
                }
                let fresh = self
                    .store
                    .get_versioned(&work_key, MAX_STORED_REQUEST_BYTES)
                    .await?;
                if (self.clock)() >= state.stored.created_at.saturating_add(120)
                    || fresh.as_ref().is_none_or(|v| v.bytes != bytes)
                {
                    return Ok(SubmitOutcome {
                        accepted: true,
                        job_id,
                    });
                }
                self.launcher
                    .launch_before(&job_id, state.stored.created_at.saturating_add(120))
                    .await?;
                let mut launched = state;
                launched.launched = true;
                self.store
                    .compare_exchange(
                        &work_key,
                        Some(&owned.revision),
                        &serde_json::to_vec(&launched).map_err(|_| ServiceError::Unavailable)?,
                    )
                    .await?;
            }
            return Ok(SubmitOutcome {
                accepted: true,
                job_id,
            });
        }
        Err(ServiceError::Unavailable)
    }

    /// A fresh link for the result of `job_id`, for the worker that holds its upload token.
    pub async fn upload_link(&self, job_id: &str, token: &str) -> Result<UploadLink, ServiceError> {
        let paths = JobPaths::new(job_id).map_err(|_| ServiceError::InvalidRequest)?;
        let token = hex::decode(token).map_err(|_| ServiceError::NotFound)?;
        upload_mac(&self.config.job_secret, job_id)
            .map_err(|_| ServiceError::Unavailable)?
            .verify_slice(&token)
            .map_err(|_| ServiceError::NotFound)?;
        let stored = self
            .store
            .get(&paths.request, MAX_STORED_REQUEST_BYTES)
            .await?
            .ok_or(ServiceError::NotFound)?;
        let stored: StoredRequest =
            serde_json::from_slice(&stored).map_err(|_| ServiceError::InvalidStoredResult)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| ServiceError::Unavailable)?
            .as_secs();
        if stored.job_id != job_id || !stored_request_is_live(&stored, now) {
            return Err(ServiceError::NotFound);
        }
        let upload_url = self
            .store
            .upload_url(&paths.terminal, UPLOAD_LINK_TTL_SECONDS)
            .await?;
        Ok(UploadLink { upload_url })
    }

    pub async fn poll(&self, job_id: &str) -> Result<PollOutcome, ServiceError> {
        let paths = JobPaths::new(job_id).map_err(|_| ServiceError::InvalidRequest)?;
        let terminal = self.completion_bytes(&paths).await?;
        let bytes = match terminal {
            Some(bytes) => bytes,
            None => {
                let request = self
                    .store
                    .get(&paths.request, self.config.max_result_bytes)
                    .await?
                    .ok_or(ServiceError::NotFound)?;
                let stored: StoredRequest = serde_json::from_slice(&request)
                    .map_err(|_| ServiceError::InvalidStoredResult)?;
                if stored.schema_version != STORED_REQUEST_SCHEMA_VERSION
                    || stored.job_id != job_id
                    || verify_job_request_binding(job_id, &stored.request).is_err()
                    || stored.expires_at.saturating_sub(stored.created_at)
                        != self.config.job_ttl_seconds
                {
                    return Err(ServiceError::InvalidStoredResult);
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| ServiceError::Unavailable)?
                    .as_secs();
                return Ok(PollOutcome {
                    job_id: job_id.to_owned(),
                    status: if now > stored.expires_at {
                        "expired"
                    } else {
                        "pending"
                    }
                    .to_owned(),
                    api_verified: false,
                    payload: None,
                    download: None,
                });
            }
        };
        let terminal = self.parse_terminal(&bytes, Some(job_id))?;
        if terminal.status == TerminalStatus::Completed {
            let request_bytes = match self
                .store
                .get(
                    &format!("control/completion-requests/{job_id}.json"),
                    MAX_STORED_REQUEST_BYTES,
                )
                .await?
            {
                Some(bytes) => bytes,
                None => self
                    .store
                    .get(&paths.request, MAX_STORED_REQUEST_BYTES)
                    .await?
                    .ok_or(ServiceError::InvalidStoredResult)?,
            };
            let stored: StoredRequest = serde_json::from_slice(&request_bytes)
                .map_err(|_| ServiceError::InvalidStoredResult)?;
            if stored.job_id != job_id || !stored_request_is_live(&stored, stored.created_at) {
                return Err(ServiceError::InvalidStoredResult);
            }
            self.verify_completion(&stored, &terminal).await?;
            self.retain_completion(&stored, &bytes).await?;
            self.publish_settlement(&stored, &bytes, &terminal).await?;
            return self
                .terminal_outcome(
                    &format!("control/completions/{job_id}.json"),
                    bytes,
                    terminal,
                )
                .await;
        }
        self.terminal_outcome(&paths.terminal, bytes, terminal)
            .await
    }

    pub async fn settlement(
        &self,
        chain_id: u64,
        registry: &str,
        defi_insurance: &str,
        incident_id: &str,
        root: &str,
    ) -> Result<PollOutcome, ServiceError> {
        if chain_id != self.config.chain_id {
            return Err(ServiceError::InvalidRequest);
        }
        let locator = SettlementLocator::new(chain_id, registry, defi_insurance, incident_id, root)
            .map_err(|_| ServiceError::InvalidRequest)?;
        if locator.registry
            != normalize_registry(&self.config.registry)
                .map_err(|_| ServiceError::InvalidRequest)?
        {
            return Err(ServiceError::InvalidRequest);
        }
        let mut key = locator.key();
        let bytes = match self.store.get(&key, self.config.max_result_bytes).await? {
            Some(bytes) => bytes,
            None => {
                key = locator
                    .key()
                    .replacen("settlements/v2/", "settlements/v1/", 1);
                self.store
                    .get(&key, self.config.max_result_bytes)
                    .await?
                    .ok_or(ServiceError::NotFound)?
            }
        };
        let terminal = self.parse_terminal(&bytes, None)?;
        if terminal.status != TerminalStatus::Completed
            || settlement_locator_from_terminal(&terminal, &self.config.registry)? != Some(locator)
        {
            return Err(ServiceError::InvalidStoredResult);
        }
        let request = CanonicalRequest::Settlement(CanonicalSettlementRequest {
            chain_id: self.config.chain_id,
            incident_id: incident_id.to_owned(),
            registry: normalize_registry(registry).map_err(|_| ServiceError::InvalidRequest)?,
        });
        verify_job_request_binding(&terminal.job_id, &request)
            .map_err(|_| ServiceError::InvalidStoredResult)?;
        self.completion_verifier
            .as_ref()
            .ok_or(ServiceError::Unavailable)?
            .verify(&request, &terminal)
            .await?;
        self.terminal_outcome(&key, bytes, terminal).await
    }

    fn parse_terminal(
        &self,
        bytes: &[u8],
        expected_job_id: Option<&str>,
    ) -> Result<TerminalEnvelope, ServiceError> {
        if bytes.len() > self.config.max_result_bytes {
            return Err(ServiceError::InvalidStoredResult);
        }
        let terminal: TerminalEnvelope =
            serde_json::from_slice(bytes).map_err(|_| ServiceError::InvalidStoredResult)?;
        if terminal.schema_version != 1
            || expected_job_id.is_some_and(|job_id| terminal.job_id != job_id)
            || JobPaths::new(&terminal.job_id).is_err()
            || !terminal.payload.is_object()
        {
            return Err(ServiceError::InvalidStoredResult);
        }
        Ok(terminal)
    }

    async fn verify_completion(
        &self,
        stored: &StoredRequest,
        terminal: &TerminalEnvelope,
    ) -> Result<(), ServiceError> {
        if matches!(stored.request, CanonicalRequest::Open(_)) {
            return Ok(());
        }
        self.completion_verifier
            .as_ref()
            .ok_or(ServiceError::Unavailable)?
            .verify(&stored.request, terminal)
            .await?;
        let locator = settlement_locator_from_terminal(terminal, &self.config.registry)?
            .ok_or(ServiceError::InvalidStoredResult)?;
        if !matches!(&stored.request, CanonicalRequest::Settlement(request)
            if request.incident_id == locator.incident_id && request.registry == locator.registry)
            || locator.defi_insurance
                != normalize_address(&self.config.defi_insurance)
                    .map_err(|_| ServiceError::InvalidRequest)?
        {
            return Err(ServiceError::InvalidStoredResult);
        }
        Ok(())
    }

    /// Seal a verified completion using the same CAS namespace as retry takeover.
    /// If takeover won first, an old worker can keep its own evidence but cannot
    /// publish into shared discovery or overwrite the new attempt.
    async fn seal_settlement_completion(
        &self,
        stored: &StoredRequest,
    ) -> Result<bool, ServiceError> {
        let work_id = canonical_work_id(&stored.request, &self.config.defi_insurance)?;
        let key = format!("control/work/{work_id}.json");
        for _ in 0..16 {
            let Some(current) = self
                .store
                .get_versioned(&key, MAX_STORED_REQUEST_BYTES)
                .await?
            else {
                return Ok(false);
            };
            let mut state: WorkAttempt = serde_json::from_slice(&current.bytes)
                .map_err(|_| ServiceError::InvalidStoredResult)?;
            if state.stored != *stored {
                return Ok(false);
            }
            if state.completed {
                return Ok(true);
            }
            state.completed = true;
            if self
                .store
                .compare_exchange(
                    &key,
                    Some(&current.revision),
                    &serde_json::to_vec(&state).map_err(|_| ServiceError::Unavailable)?,
                )
                .await?
            {
                return Ok(true);
            }
        }
        Err(ServiceError::Unavailable)
    }

    async fn completion_bytes(&self, paths: &JobPaths) -> Result<Option<Vec<u8>>, ServiceError> {
        // Authenticate any currently supplied candidate; use durable evidence only
        // after the worker terminal has expired, never to mask a corrupt candidate.
        match self
            .store
            .get(&paths.terminal, self.config.max_result_bytes)
            .await?
        {
            Some(bytes) => Ok(Some(bytes)),
            None => {
                self.store
                    .get(
                        &paths
                            .terminal
                            .replacen("terminal/", "control/completions/", 1),
                        self.config.max_result_bytes,
                    )
                    .await
            }
        }
    }

    async fn retain_completion(
        &self,
        stored: &StoredRequest,
        bytes: &[u8],
    ) -> Result<(), ServiceError> {
        // Both immutable objects precede the completion CAS. A crash at any point
        // can be replayed; no sealed state depends on lifecycle-expiring bytes.
        for (key, value) in [
            (
                format!("control/completions/{}.json", stored.job_id),
                bytes.to_vec(),
            ),
            (
                format!("control/completion-requests/{}.json", stored.job_id),
                serde_json::to_vec(stored).map_err(|_| ServiceError::Unavailable)?,
            ),
        ] {
            if let CreateOutcome::Exists(existing) = self.store.create(&key, &value).await?
                && existing != value
            {
                return Err(ServiceError::InvalidStoredResult);
            }
        }
        Ok(())
    }

    async fn publish_settlement(
        &self,
        stored: &StoredRequest,
        bytes: &[u8],
        terminal: &TerminalEnvelope,
    ) -> Result<(), ServiceError> {
        let Some(locator) = settlement_locator_from_terminal(terminal, &self.config.registry)?
        else {
            return Ok(());
        };
        let request_matches = matches!(
            &stored.request,
            CanonicalRequest::Settlement(request)
                if request.incident_id == locator.incident_id
                    && request.registry == locator.registry
        );
        if stored.schema_version != STORED_REQUEST_SCHEMA_VERSION
            || stored.job_id != terminal.job_id
            || verify_job_request_binding(&stored.job_id, &stored.request).is_err()
            || !request_matches
        {
            return Err(ServiceError::InvalidStoredResult);
        }

        // Callers have authenticated and durably retained these exact bytes.
        if !self.seal_settlement_completion(stored).await? {
            return Ok(());
        }
        let key = locator.key();
        if let CreateOutcome::Exists(existing) = self.store.create(&key, bytes).await? {
            let existing_terminal = self.parse_terminal(&existing, None)?;
            verify_job_request_binding(&existing_terminal.job_id, &stored.request)
                .map_err(|_| ServiceError::InvalidStoredResult)?;
            self.verify_completion(stored, &existing_terminal).await?;
            if existing_terminal.status != TerminalStatus::Completed
                || settlement_locator_from_terminal(&existing_terminal, &self.config.registry)?
                    != Some(locator)
            {
                return Err(ServiceError::InvalidStoredResult);
            }
        }
        Ok(())
    }

    async fn terminal_outcome(
        &self,
        key: &str,
        bytes: Vec<u8>,
        terminal: TerminalEnvelope,
    ) -> Result<PollOutcome, ServiceError> {
        let status = match terminal.status {
            TerminalStatus::Completed => "completed",
            TerminalStatus::Failed => "failed",
        };
        let job_id = terminal.job_id;
        let (payload, download) = if bytes.len() <= self.config.max_inline_result_bytes {
            (Some(terminal.payload), None)
        } else {
            let url = self
                .store
                .download_url(key, self.config.result_url_ttl_seconds)
                .await?;
            (
                None,
                Some(ResultDownload {
                    url,
                    sha256: hex::encode(Sha256::digest(&bytes)),
                    bytes: bytes.len(),
                    expires_in_seconds: self.config.result_url_ttl_seconds,
                }),
            )
        };
        Ok(PollOutcome {
            job_id,
            status: status.to_owned(),
            api_verified: false,
            payload,
            download,
        })
    }
}

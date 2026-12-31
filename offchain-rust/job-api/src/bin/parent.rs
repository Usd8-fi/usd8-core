#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("usd8-tee-parent requires Linux");
    std::process::exit(2);
}

#[cfg(target_os = "linux")]
mod linux {
    use aws_credential_types::provider::ProvideCredentials;

    use aws_types::region::Region;
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::env;
    use std::fs::File;
    use std::io::Read;
    use std::path::Path;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::copy_bidirectional;
    use tokio::net::TcpStream;
    use tokio::process::Command;
    use tokio::time::{sleep, timeout};
    use tokio_vsock::{VsockAddr, VsockListener, VsockStream};
    use usd8_tee_job_api::{
        JOB_WIRE_SCHEMA_VERSION, JobPaths, JobWireRequest, KMS_RELAY_AUTHORITY, KMS_RELAY_PORT,
        MAX_CIPHERTEXT_BYTES, MAX_STORED_REQUEST_BYTES, MAX_WIRE_REQUEST_BYTES,
        PARENT_HTTP_TIMEOUT_SECONDS, RPC_RELAYS, STORE_RESULT_WAITS_SECONDS,
        STORED_REQUEST_SCHEMA_VERSION, StoredRequest, TerminalEnvelope, WorkerCredentials,
        chain_requires_drpc_key, parent_timeout_seconds, read_terminal, request_upload_link,
        store_result, write_frame_async,
    };

    type Error = Box<dyn std::error::Error + Send + Sync>;
    const ENCLAVE_CID: u32 = 16;
    const JOB_PORT: u32 = 5000;

    struct Config {
        job_id: String,
        region: String,
        eif_path: String,
        eif_sha256: String,
        request_get_url: String,
        signer_get_url: String,
        drpc_get_url: String,
        upload_link_url: String,
        upload_token: String,
    }

    impl Config {
        fn load() -> Result<Self, Error> {
            let value = Self {
                job_id: env::var("USD8_JOB_ID")?,
                region: env::var("AWS_REGION")?,
                eif_path: env::var("USD8_EIF_PATH")
                    .unwrap_or_else(|_| "/opt/usd8/enclave.eif".to_owned()),
                eif_sha256: env::var("USD8_EIF_SHA256")?.to_ascii_lowercase(),
                request_get_url: capability_url("USD8_REQUEST_GET_URL_HEX")?,
                signer_get_url: capability_url("USD8_SIGNER_GET_URL_HEX")?,
                drpc_get_url: optional_capability_url("USD8_DRPC_GET_URL_HEX")?,
                upload_link_url: capability_url("USD8_UPLOAD_LINK_URL_HEX")?,
                upload_token: env::var("USD8_UPLOAD_TOKEN")?,
            };
            JobPaths::new(&value.job_id)?;
            if value.region != "eu-central-1"
                || value.eif_sha256.len() != 64
                || !value
                    .eif_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
                || !Path::new(&value.eif_path).is_absolute()
            {
                return Err("invalid parent configuration".into());
            }
            Ok(value)
        }
    }

    fn capability_url(name: &str) -> Result<String, Error> {
        let value = String::from_utf8(hex::decode(env::var(name)?)?)?;
        if value.len() > 4096
            || !value.starts_with("https://")
            || value.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err("invalid worker capability".into());
        }
        Ok(value)
    }

    /// Empty for keyless chains (no dRPC capability is issued); otherwise a URL.
    fn optional_capability_url(name: &str) -> Result<String, Error> {
        if env::var(name)?.is_empty() {
            return Ok(String::new());
        }
        capability_url(name)
    }

    fn verify_eif(path: &str, expected: &str) -> Result<(), Error> {
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        if hex::encode(hasher.finalize()) != expected {
            return Err("EIF checksum mismatch".into());
        }
        Ok(())
    }

    async fn get_capability(
        client: &reqwest::Client,
        url: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, Error> {
        let response = client.get(url).send().await?.error_for_status()?;
        if response
            .content_length()
            .is_some_and(|length| length as usize > max_bytes)
        {
            return Err("capability response exceeds limit".into());
        }
        let bytes = response.bytes().await?.to_vec();
        if bytes.len() > max_bytes {
            return Err("capability response exceeds limit".into());
        }
        Ok(bytes)
    }

    /// The machine's login as it is now. AWS replaces it before it expires.
    async fn current_credentials(sdk: &aws_config::SdkConfig) -> Result<WorkerCredentials, Error> {
        let provider = sdk
            .credentials_provider()
            .ok_or("AWS credentials unavailable")?;
        let credentials = provider.provide_credentials().await?;
        let token = credentials
            .session_token()
            .ok_or("session token required")?;
        Ok(WorkerCredentials {
            access_key_id: credentials.access_key_id().to_owned(),
            secret_access_key: credentials.secret_access_key().to_owned(),
            session_token: token.to_owned(),
        })
    }

    async fn proxy(listener: VsockListener, destination: &'static str) -> Result<(), Error> {
        loop {
            let (mut enclave, _) = listener.accept().await?;
            tokio::spawn(async move {
                if let Ok(mut upstream) = TcpStream::connect(destination).await {
                    let _ = copy_bidirectional(&mut enclave, &mut upstream).await;
                }
            });
        }
    }

    async fn connect_enclave() -> Result<VsockStream, Error> {
        for _ in 0..120 {
            match VsockStream::connect(VsockAddr::new(ENCLAVE_CID, JOB_PORT)).await {
                Ok(stream) => return Ok(stream),
                Err(_) => sleep(Duration::from_secs(1)).await,
            }
        }
        Err("enclave did not become ready".into())
    }

    async fn execute(
        config: &Config,
        client: &reqwest::Client,
        sdk: &aws_config::SdkConfig,
    ) -> Result<TerminalEnvelope, Error> {
        verify_eif(&config.eif_path, &config.eif_sha256)?;
        // If a result cannot be stored, find out now and not after hours of computation.
        request_upload_link(client, &config.upload_link_url, &config.upload_token).await?;
        let request_bytes =
            get_capability(client, &config.request_get_url, MAX_STORED_REQUEST_BYTES).await?;
        let request: StoredRequest = serde_json::from_slice(&request_bytes)?;
        if request.schema_version != STORED_REQUEST_SCHEMA_VERSION
            || request.job_id != config.job_id
        {
            return Err("stored request binding mismatch".into());
        }
        let signer = get_capability(client, &config.signer_get_url, MAX_CIPHERTEXT_BYTES).await?;
        if chain_requires_drpc_key(request.request.chain_id()) == config.drpc_get_url.is_empty() {
            return Err("dRPC capability does not match the job chain".into());
        }
        let drpc = if config.drpc_get_url.is_empty() {
            Vec::new()
        } else {
            get_capability(client, &config.drpc_get_url, MAX_CIPHERTEXT_BYTES).await?
        };
        // Relay only the RPC of the chain this job targets; the enclave's CONNECT
        // filter maps each authority to the same fixed port.
        let chain_id = request.request.chain_id();
        let rpc_relay = RPC_RELAYS
            .iter()
            .find(|relay| relay.chain_id == chain_id)
            .ok_or("unsupported chain")?;
        let response_timeout = parent_timeout_seconds(&request.request);
        let wire = JobWireRequest {
            schema_version: JOB_WIRE_SCHEMA_VERSION,
            stored_request: request,
            region: config.region.clone(),
            credentials: current_credentials(sdk).await?,
            signer_ciphertext_b64: base64::engine::general_purpose::STANDARD.encode(signer),
            drpc_ciphertext_b64: base64::engine::general_purpose::STANDARD.encode(drpc),
        };

        let kms_proxy = VsockListener::bind(VsockAddr::new(libc::VMADDR_CID_ANY, KMS_RELAY_PORT))?;
        let rpc_proxy = VsockListener::bind(VsockAddr::new(libc::VMADDR_CID_ANY, rpc_relay.port))?;
        tokio::spawn(proxy(kms_proxy, KMS_RELAY_AUTHORITY));
        tokio::spawn(proxy(rpc_proxy, rpc_relay.authority));
        let status = Command::new("/usr/bin/nitro-cli")
            .args([
                "run-enclave",
                "--eif-path",
                &config.eif_path,
                "--cpu-count",
                "2",
                "--memory",
                "12288",
                "--enclave-cid",
                &ENCLAVE_CID.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await?;
        if !status.success() {
            return Err("nitro-cli failed to start enclave".into());
        }
        let mut stream = connect_enclave().await?;
        write_frame_async(&mut stream, &wire, MAX_WIRE_REQUEST_BYTES).await?;
        let terminal = timeout(
            Duration::from_secs(response_timeout),
            read_terminal(&mut stream, || current_credentials(sdk)),
        )
        .await??;
        if terminal.schema_version != 1 || terminal.job_id != config.job_id {
            return Err("enclave response binding mismatch".into());
        }
        Ok(terminal)
    }

    pub async fn run() -> Result<(), Error> {
        let config = Config::load()?;
        let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new(config.region.clone()))
            .load()
            .await;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(PARENT_HTTP_TIMEOUT_SECONDS))
            .build()?;
        let terminal = match execute(&config, &client, &sdk).await {
            Ok(terminal) => terminal,
            Err(_) => TerminalEnvelope::failed(&config.job_id, "PARENT_FAILED"),
        };
        store_result(
            &client,
            &config.upload_link_url,
            &config.upload_token,
            &terminal,
            &STORE_RESULT_WAITS_SECONDS.map(Duration::from_secs),
        )
        .await
    }
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() {
    if linux::run().await.is_err() {
        std::process::exit(1);
    }
}

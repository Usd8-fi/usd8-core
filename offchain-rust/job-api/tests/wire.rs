use usd8_tee_job_api::{
    CanonicalRequest, CanonicalSettlementRequest, EnclaveMessage, JOB_WIRE_SCHEMA_VERSION,
    JobWireRequest, MAX_ACCESS_KEY_ID_BYTES, MAX_CIPHERTEXT_B64_BYTES, MAX_CIPHERTEXT_BYTES,
    MAX_SECRET_ACCESS_KEY_BYTES, MAX_SESSION_TOKEN_BYTES, MAX_WIRE_REQUEST_BYTES,
    STORED_REQUEST_SCHEMA_VERSION, StoredRequest, TerminalEnvelope, WireError, WorkerCredentials,
    read_frame_async, read_terminal, request_credentials, write_frame_async,
};

async fn check_response_boundary(max_bytes: usize) {
    use tokio::io::AsyncWriteExt;
    // JSON quotes consume two bytes. Exercise the actual transport at its limit.
    let value = "x".repeat(max_bytes - 2);
    let (mut left, mut right) = tokio::io::duplex(64 * 1024);
    let writer = tokio::spawn(async move { write_frame_async(&mut left, &value, max_bytes).await });
    let mut received = read_frame_async::<_, String>(&mut right, max_bytes)
        .await
        .unwrap();
    assert_eq!(received.len(), max_bytes - 2);
    assert!(received.bytes().all(|byte| byte == b'x'));
    writer.await.unwrap().unwrap();

    received.push('x');
    assert_eq!(
        write_frame_async(&mut tokio::io::sink(), &received, max_bytes)
            .await
            .unwrap_err(),
        WireError::TooLarge
    );
    let (mut left, mut right) = tokio::io::duplex(4);
    left.write_all(&((max_bytes + 1) as u32).to_be_bytes())
        .await
        .unwrap();
    assert_eq!(
        read_frame_async::<_, String>(&mut right, max_bytes)
            .await
            .unwrap_err(),
        WireError::TooLarge
    );
}

#[tokio::test]
async fn response_accepts_64_mib_and_rejects_one_byte_more() {
    use usd8_tee_job_api::MAX_RESULT_BYTES;
    assert_eq!(MAX_RESULT_BYTES, 64 * 1024 * 1024);
    check_response_boundary(MAX_RESULT_BYTES).await;
}

#[tokio::test]
#[ignore = "128 MiB capacity experiment; does not change the configured 64 MiB limit"]
async fn candidate_response_accepts_128_mib_and_rejects_one_byte_more() {
    check_response_boundary(128 * 1024 * 1024).await;
}

fn credentials(session_token: &str) -> WorkerCredentials {
    WorkerCredentials {
        access_key_id: "AKIA_TEST".into(),
        secret_access_key: "secret".into(),
        session_token: session_token.into(),
    }
}

fn request() -> JobWireRequest {
    JobWireRequest {
        schema_version: JOB_WIRE_SCHEMA_VERSION,
        stored_request: StoredRequest {
            schema_version: STORED_REQUEST_SCHEMA_VERSION,
            job_id: "a".repeat(64),
            request: CanonicalRequest::Settlement(CanonicalSettlementRequest {
                chain_id: 1,
                incident_id: "7".into(),
                registry: "0x1111111111111111111111111111111111111111".into(),
            }),
            created_at: 1,
            expires_at: 1_801,
        },
        region: "eu-central-1".into(),
        credentials: credentials("start"),
        signer_ciphertext_b64: "c2lnbmVy".into(),
        drpc_ciphertext_b64: "ZHJwYw==".into(),
    }
}

#[tokio::test]
async fn frame_round_trip_is_length_delimited_and_bounded() {
    let (mut left, mut right) = tokio::io::duplex(4096);
    let value = request();
    let sent = value.clone();
    let writer = tokio::spawn(async move { write_frame_async(&mut left, &sent, 4096).await });
    assert_eq!(
        read_frame_async::<_, JobWireRequest>(&mut right, 4096)
            .await
            .unwrap(),
        value
    );
    writer.await.unwrap().unwrap();
}

#[tokio::test]
async fn maximum_valid_wire_request_accounts_for_base64_and_json_expansion() {
    let mut value = request();
    let escaped = "\u{0001}";
    value.credentials.access_key_id = escaped.repeat(MAX_ACCESS_KEY_ID_BYTES);
    value.credentials.secret_access_key = escaped.repeat(MAX_SECRET_ACCESS_KEY_BYTES);
    value.credentials.session_token = escaped.repeat(MAX_SESSION_TOKEN_BYTES);
    assert_eq!(
        MAX_CIPHERTEXT_B64_BYTES,
        4 * MAX_CIPHERTEXT_BYTES.div_ceil(3)
    );
    let ciphertext_b64 = format!(
        "{}==",
        "Q".repeat(MAX_CIPHERTEXT_B64_BYTES.saturating_sub(2))
    );
    value.signer_ciphertext_b64 = ciphertext_b64.clone();
    value.drpc_ciphertext_b64 = ciphertext_b64;
    assert!(serde_json::to_vec(&value).unwrap().len() <= MAX_WIRE_REQUEST_BYTES);

    let (mut left, mut right) = tokio::io::duplex(MAX_WIRE_REQUEST_BYTES + 4);
    let sent = value.clone();
    let writer =
        tokio::spawn(
            async move { write_frame_async(&mut left, &sent, MAX_WIRE_REQUEST_BYTES).await },
        );
    assert_eq!(
        read_frame_async::<_, JobWireRequest>(&mut right, MAX_WIRE_REQUEST_BYTES)
            .await
            .unwrap(),
        value
    );
    writer.await.unwrap().unwrap();
}

#[tokio::test]
async fn frame_rejects_oversized_and_truncated_payloads() {
    assert_eq!(
        write_frame_async(&mut tokio::io::sink(), &request(), 8)
            .await
            .unwrap_err(),
        WireError::TooLarge
    );
    let (mut left, mut right) = tokio::io::duplex(8);
    use tokio::io::AsyncWriteExt;
    left.write_all(&[0, 0, 0, 2, b'{']).await.unwrap();
    left.shutdown().await.unwrap();
    assert_eq!(
        read_frame_async::<_, JobWireRequest>(&mut right, 8)
            .await
            .unwrap_err(),
        WireError::Io
    );
}

#[test]
fn wire_request_debug_never_exposes_credentials_or_ciphertext() {
    let text = format!("{:?}", request());
    for secret in ["AKIA_TEST", "secret", "token", "c2lnbmVy", "ZHJwYw=="] {
        assert!(!text.contains(secret));
    }
    assert!(text.contains("[REDACTED]"));
}

/// The login can expire during a long computation, so the enclave asks for it again.
#[tokio::test]
async fn enclave_gets_the_current_login_before_signing() {
    let (mut enclave, mut parent) = tokio::io::duplex(1024);
    let job = tokio::spawn(async move {
        let login = request_credentials(&mut enclave).await.unwrap();
        let terminal = TerminalEnvelope::completed("job", login.session_token.into());
        let message = EnclaveMessage::Terminal(terminal);
        write_frame_async(&mut enclave, &message, 4096)
            .await
            .unwrap();
    });
    let terminal =
        read_terminal::<_, WireError, _>(&mut parent, || async { Ok(credentials("current")) })
            .await
            .unwrap();
    assert_eq!(terminal.payload, "current");
    job.await.unwrap();
}

#[tokio::test]
async fn a_failed_job_ends_without_a_login_and_a_second_request_is_refused() {
    let failed = EnclaveMessage::Terminal(TerminalEnvelope::failed("job", "FAILED"));
    for (messages, ends_well) in [
        (vec![failed], true),
        (vec![EnclaveMessage::NeedCredentials; 2], false),
    ] {
        let (mut enclave, mut parent) = tokio::io::duplex(4096);
        for message in &messages {
            write_frame_async(&mut enclave, message, 4096)
                .await
                .unwrap();
        }
        let login = || async { Ok(credentials("current")) };
        let result = read_terminal::<_, WireError, _>(&mut parent, login).await;
        assert_eq!(result.is_ok(), ends_well);
    }
}

#[tokio::test]
async fn an_incomplete_login_is_refused_and_logins_are_never_printed() {
    for bad in ["", &"x".repeat(MAX_SESSION_TOKEN_BYTES + 1)] {
        let (mut enclave, mut parent) = tokio::io::duplex(64 * 1024);
        write_frame_async(&mut parent, &credentials(bad), MAX_WIRE_REQUEST_BYTES)
            .await
            .unwrap();
        assert!(request_credentials(&mut enclave).await.is_err());
    }
    let printed = format!("{:?} {:?}", credentials("token-value"), request());
    assert!(!printed.contains("AKIA_TEST") && !printed.contains("token-value"));
}

use usd8_tee_job_api::{
    CanonicalOpenRequest, CanonicalRequest, CanonicalSettlementRequest, JobPaths,
    PARENT_HTTP_TIMEOUT_SECONDS, STORE_RESULT_WAITS_SECONDS, StoredRequest,
    canonicalize_open_request, canonicalize_request, derive_job_id, enclave_timeout_seconds,
    job_ttl_seconds, parent_timeout_seconds, stored_request_is_live, upload_token,
    verify_job_request_binding,
};

const REGISTRY: &str = "0x1111111111111111111111111111111111111111";

#[test]
fn request_timeouts_are_kind_specific_and_bounded() {
    let settlement = canonicalize_request(br#"{"incidentId":"7"}"#, 1, REGISTRY).unwrap();
    let open = canonicalize_open_request(
        br#"{"insuredToken":"0x2222222222222222222222222222222222222222"}"#,
        1,
        REGISTRY,
    )
    .unwrap();
    assert_eq!(enclave_timeout_seconds(&settlement), 5 * 3_600);
    assert_eq!(parent_timeout_seconds(&settlement), 18_300);
    assert_eq!(enclave_timeout_seconds(&open), 300);
    assert_eq!(parent_timeout_seconds(&open), 360);

    // enclave < parent < systemd unit < worker lifetime, so the inner limit reports first.
    let unit = include_str!("../deploy/usd8-tee-job.service");
    let minutes = unit
        .lines()
        .find_map(|line| line.strip_prefix("TimeoutStartSec=")?.strip_suffix("min"))
        .unwrap()
        .parse::<u64>()
        .unwrap();
    // Even the slowest start and the slowest upload must end before systemd stops the parent:
    // four downloads or link requests, two minutes for the enclave to answer, one to start it.
    let http = PARENT_HTTP_TIMEOUT_SECONDS;
    let start = 4 * http + 120 + 60;
    let attempts = STORE_RESULT_WAITS_SECONDS.len() as u64 + 1;
    let upload = attempts * 2 * http + STORE_RESULT_WAITS_SECONDS.iter().sum::<u64>();
    assert!(start + parent_timeout_seconds(&settlement) + upload < minutes * 60);
    assert!(minutes * 60 < job_ttl_seconds(None).unwrap());
    assert_eq!(job_ttl_seconds(None), Ok(21_000));
    assert_eq!(job_ttl_seconds(Some("86400")), Ok(86_400));
    for bad in ["1800", "20999", "86401", "", "5h"] {
        assert!(job_ttl_seconds(Some(bad)).is_err(), "{bad}");
    }
}

#[test]
fn accepts_only_canonical_fixed_registry_requests() {
    let body = br#"{"incidentId":"7"}"#;
    assert_eq!(
        canonicalize_request(body, 1, REGISTRY).unwrap(),
        CanonicalRequest::Settlement(CanonicalSettlementRequest {
            chain_id: 1,
            incident_id: "7".into(),
            registry: REGISTRY.into(),
        })
    );

    for invalid in [
        br#"{"incidentId":"07"}"#.as_slice(),
        br#"{"incidentId":7}"#.as_slice(),
        br#"{"incidentId":"7","registry":"0x2222222222222222222222222222222222222222"}"#.as_slice(),
        br#"{"incidentId":"7","registry":"0x1111111111111111111111111111111111111111","rpcUrl":"https://evil"}"#.as_slice(),
    ] {
        assert!(canonicalize_request(invalid, 1, REGISTRY).is_err());
    }
}

#[test]
fn rejects_incident_ids_outside_uint256() {
    let too_large = format!(r#"{{"incidentId":"1{}"}}"#, "0".repeat(78));
    assert!(canonicalize_request(too_large.as_bytes(), 1, REGISTRY).is_err());
}

#[test]
fn job_id_binds_secret_idempotency_key_and_canonical_request() {
    let request = CanonicalRequest::Settlement(CanonicalSettlementRequest {
        chain_id: 1,
        incident_id: "7".into(),
        registry: REGISTRY.into(),
    });
    let id = derive_job_id(
        b"a sufficiently long deployment secret",
        "request-123",
        &request,
    )
    .unwrap();
    assert_eq!(id.len(), 64);
    assert!(
        id.bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    assert_eq!(
        id,
        derive_job_id(
            b"a sufficiently long deployment secret",
            "request-123",
            &request
        )
        .unwrap()
    );
    assert_ne!(
        id,
        derive_job_id(
            b"a sufficiently long deployment secret",
            "request-124",
            &request
        )
        .unwrap()
    );
    assert!(derive_job_id(b"short", "request-123", &request).is_err());
    assert!(derive_job_id(b"a sufficiently long deployment secret", "", &request).is_err());
    assert!(
        derive_job_id(
            b"a sufficiently long deployment secret",
            &"x".repeat(129),
            &request
        )
        .is_err()
    );
}

/// The same secret makes job ids and upload tokens, so each use needs its own prefix. Both
/// values were computed outside this program.
#[test]
fn job_ids_and_upload_tokens_use_the_secret_with_different_prefixes() {
    let secret = b"a sufficiently long deployment secret";
    let request = canonicalize_request(br#"{"incidentId":"7"}"#, 1, REGISTRY).unwrap();
    assert_eq!(
        derive_job_id(secret, "request-123", &request).unwrap(),
        "90b10f4cab9cd8db7dabb0d6bb5b48b246bc3611a02aea283520048f50c7e54b"
    );
    assert_eq!(
        upload_token(secret, &"ab".repeat(32)).unwrap(),
        "4e7ca884dba32b0699a1b291067dcf48849236a50f7df7063cc2de735f55427f"
    );
}

#[test]
fn enclave_visible_job_id_commitment_rejects_request_substitution() {
    let original = CanonicalRequest::Settlement(CanonicalSettlementRequest {
        chain_id: 1,
        incident_id: "7".into(),
        registry: REGISTRY.into(),
    });
    let substituted = CanonicalRequest::Open(CanonicalOpenRequest {
        chain_id: 1,
        insured_token: "0x2222222222222222222222222222222222222222".into(),
        registry: REGISTRY.into(),
    });
    let job_id = derive_job_id(
        b"a sufficiently long deployment secret",
        "request-123",
        &original,
    )
    .unwrap();

    verify_job_request_binding(&job_id, &original).unwrap();
    assert!(verify_job_request_binding(&job_id, &substituted).is_err());
}

#[test]
fn open_request_is_canonical_and_job_kind_is_domain_bound() {
    let body = br#"{"insuredToken":"0x2222222222222222222222222222222222222222"}"#;
    let open = canonicalize_open_request(body, 1, REGISTRY).unwrap();
    assert_eq!(
        open,
        CanonicalRequest::Open(CanonicalOpenRequest {
            chain_id: 1,
            insured_token: "0x2222222222222222222222222222222222222222".into(),
            registry: REGISTRY.into(),
        })
    );
    for invalid in [
        br#"{"insuredToken":"0x0000000000000000000000000000000000000000"}"#.as_slice(),
        br#"{"insuredToken":"0x2222222222222222222222222222222222222222","referenceBlock":"1234567"}"#.as_slice(),
        br#"{"insuredToken":"0x2222222222222222222222222222222222222222","registry":"0x1111111111111111111111111111111111111111"}"#.as_slice(),
    ] {
        assert!(canonicalize_open_request(invalid, 1, REGISTRY).is_err());
    }
    let settlement = CanonicalRequest::Settlement(CanonicalSettlementRequest {
        chain_id: 1,
        incident_id: "1234567".into(),
        registry: REGISTRY.into(),
    });
    assert_ne!(
        derive_job_id(b"a sufficiently long deployment secret", "same-key", &open).unwrap(),
        derive_job_id(
            b"a sufficiently long deployment secret",
            "same-key",
            &settlement
        )
        .unwrap()
    );
}

#[test]
fn legacy_v2_open_jobs_are_rejected_and_must_be_drained_before_cutover() {
    let legacy_with_reference = serde_json::json!({
        "schemaVersion": 2,
        "jobId": "a".repeat(64),
        "request": {
            "kind": "open",
            "insuredToken": "0x2222222222222222222222222222222222222222",
            "registry": REGISTRY,
            "referenceBlock": "1234567"
        },
        "createdAt": 1,
        "expiresAt": 1801
    });
    assert!(serde_json::from_value::<StoredRequest>(legacy_with_reference).is_err());

    let request = CanonicalRequest::Open(CanonicalOpenRequest {
        chain_id: 1,
        insured_token: "0x2222222222222222222222222222222222222222".into(),
        registry: REGISTRY.into(),
    });
    let job_id = derive_job_id(
        b"a sufficiently long deployment secret",
        "legacy-v2",
        &request,
    )
    .unwrap();
    let legacy_without_reference = StoredRequest {
        schema_version: 2,
        job_id,
        request,
        created_at: 1,
        expires_at: 1_801,
    };
    assert!(!stored_request_is_live(&legacy_without_reference, 2));
}

#[test]
fn job_paths_are_fixed_and_non_overlapping() {
    let paths = JobPaths::new(&"a".repeat(64)).unwrap();
    assert_eq!(paths.request, format!("requests/{}.json", "a".repeat(64)));
    assert_eq!(paths.terminal, format!("terminal/{}.json", "a".repeat(64)));
    assert!(JobPaths::new("../escape").is_err());
}

#[test]
fn chain_is_part_of_the_canonical_request_and_job_id() {
    let body = br#"{"incidentId":"7"}"#;
    let mainnet = canonicalize_request(body, 1, REGISTRY).unwrap();
    let sepolia = canonicalize_request(body, 11_155_111, REGISTRY).unwrap();
    assert_eq!(mainnet.chain_id(), 1);
    assert_eq!(sepolia.chain_id(), 11_155_111);
    assert_eq!(
        serde_json::to_value(&sepolia).unwrap()["chainId"],
        serde_json::json!(11_155_111)
    );
    let job_id = derive_job_id(b"a sufficiently long deployment secret", "key", &mainnet).unwrap();
    verify_job_request_binding(&job_id, &mainnet).unwrap();
    assert!(verify_job_request_binding(&job_id, &sepolia).is_err());
    for chain in [0, 5, 17_000, 8_453] {
        assert!(canonicalize_request(body, chain, REGISTRY).is_err());
        assert!(
            canonicalize_open_request(
                br#"{"insuredToken":"0x2222222222222222222222222222222222222222"}"#,
                chain,
                REGISTRY,
            )
            .is_err()
        );
    }
    // A caller cannot choose the chain through the public body.
    assert!(
        canonicalize_request(br#"{"incidentId":"7","chainId":11155111}"#, 1, REGISTRY).is_err()
    );
}

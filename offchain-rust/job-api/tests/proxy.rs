use usd8_tee_job_api::{
    KMS_RELAY_PORT, RPC_RELAYS, chain_requires_drpc_key, connect_proxy_port, is_supported_chain,
};

const KMS: &[u8] =
    b"CONNECT kms.eu-central-1.amazonaws.com:443 HTTP/1.1\r\nHost: kms.eu-central-1.amazonaws.com:443\r\n\r\n";
const MAINNET_RPC: &[u8] = b"CONNECT lb.drpc.org:443 HTTP/1.1\r\nHost: lb.drpc.org:443\r\n\r\n";
const SEPOLIA_RPC: &[u8] = b"CONNECT rpc.sepolia.ethpandaops.io:443 HTTP/1.1\r\n\r\n";

#[test]
fn connect_proxy_reaches_kms_always_and_only_the_job_chains_rpc() {
    for chain in [None, Some(1), Some(11_155_111)] {
        assert_eq!(connect_proxy_port(KMS, chain), Some(KMS_RELAY_PORT));
    }
    // Before a job has validated, no RPC is reachable.
    assert_eq!(connect_proxy_port(MAINNET_RPC, None), None);
    assert_eq!(connect_proxy_port(SEPOLIA_RPC, None), None);
    assert_eq!(connect_proxy_port(MAINNET_RPC, Some(1)), Some(9002));
    assert_eq!(
        connect_proxy_port(SEPOLIA_RPC, Some(11_155_111)),
        Some(9003)
    );
    // Cross-chain egress is refused inside the enclave, not only by the parent.
    assert_eq!(connect_proxy_port(SEPOLIA_RPC, Some(1)), None);
    assert_eq!(connect_proxy_port(MAINNET_RPC, Some(11_155_111)), None);
    assert_eq!(connect_proxy_port(MAINNET_RPC, Some(5)), None);
}

#[test]
fn connect_proxy_rejects_malformed_or_unlisted_destinations() {
    for request in [
        b"CONNECT evil.example:443 HTTP/1.1\r\n\r\n".as_slice(),
        b"GET https://lb.drpc.org/ HTTP/1.1\r\n\r\n".as_slice(),
        b"CONNECT lb.drpc.org:80 HTTP/1.1\r\n\r\n".as_slice(),
        b"CONNECT lb.drpc.org:443 HTTP/2\r\n\r\n".as_slice(),
        b"CONNECT lb.drpc.org:443 HTTP/1.1\r\n".as_slice(),
        b"CONNECT lb.drpc.live:443 HTTP/1.1\r\n\r\n".as_slice(),
        b"CONNECT ethereum-sepolia-rpc.publicnode.com:443 HTTP/1.1\r\n\r\n".as_slice(),
        b"CONNECT rpc.sepolia.ethpandaops.io:80 HTTP/1.1\r\n\r\n".as_slice(),
    ] {
        for chain in [None, Some(1), Some(11_155_111)] {
            assert_eq!(connect_proxy_port(request, chain), None);
        }
    }
}

#[test]
fn only_mainnet_needs_the_drpc_credential() {
    assert!(chain_requires_drpc_key(1));
    assert!(!chain_requires_drpc_key(11_155_111));
    assert!(!chain_requires_drpc_key(5));
}

#[test]
fn relay_table_is_unique_and_only_serves_supported_chains() {
    for (index, left) in RPC_RELAYS.iter().enumerate() {
        assert_ne!(left.port, KMS_RELAY_PORT);
        assert!(left.authority.ends_with(":443"));
        for right in &RPC_RELAYS[index + 1..] {
            assert_ne!(left.chain_id, right.chain_id);
            assert_ne!(left.authority, right.authority);
            assert_ne!(left.port, right.port);
        }
    }
    assert!(is_supported_chain(1));
    assert!(is_supported_chain(11_155_111));
    for chain in [0, 5, 17_000, 8_453, u64::MAX] {
        assert!(!is_supported_chain(chain));
    }
}

/// The job-api relay table must describe exactly the settlement crate's network
/// table, or the enclave could reach an RPC the settlement code does not expect.
#[cfg(any(feature = "lambda", feature = "worker"))]
#[test]
fn relay_table_matches_the_settlement_network_table() {
    use usd8_settlement::network::NETWORKS;
    assert_eq!(RPC_RELAYS.len(), NETWORKS.len());
    for (relay, network) in RPC_RELAYS.iter().zip(NETWORKS.iter()) {
        assert_eq!(relay.chain_id, network.chain_id);
        assert_eq!(relay.authority, network.rpc_authority);
        assert_eq!(relay.port, network.relay_port);
        assert_eq!(relay.requires_drpc_key, network.requires_drpc_key);
    }
}

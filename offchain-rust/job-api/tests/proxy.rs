use usd8_tee_job_api::{KMS_RELAY_PORT, RPC_RELAYS, connect_proxy_port, is_supported_chain};

#[test]
fn connect_proxy_allows_only_fixed_tls_destinations() {
    assert_eq!(
        connect_proxy_port(b"CONNECT kms.eu-central-1.amazonaws.com:443 HTTP/1.1\r\nHost: kms.eu-central-1.amazonaws.com:443\r\n\r\n"),
        Some(KMS_RELAY_PORT)
    );
    assert_eq!(
        connect_proxy_port(b"CONNECT lb.drpc.org:443 HTTP/1.1\r\nHost: lb.drpc.org:443\r\n\r\n"),
        Some(9002)
    );
    assert_eq!(
        connect_proxy_port(b"CONNECT rpc.sepolia.ethpandaops.io:443 HTTP/1.1\r\n\r\n"),
        Some(9003)
    );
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
        assert_eq!(connect_proxy_port(request), None);
    }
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
    }
}

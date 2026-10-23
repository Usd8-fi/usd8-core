//! Compiled-in network allowlist.
//!
//! One measured release serves every chain in this table. The chain for a job is
//! chosen per request, but only from these entries: the RPC endpoint, its CONNECT
//! authority, the parent relay port and whether the dRPC credential may be sent
//! are all fixed here, never caller input. Any other chain ID is rejected.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkPolicy {
    pub chain_id: u64,
    pub name: &'static str,
    pub rpc_url: &'static str,
    pub rpc_authority: &'static str,
    pub requires_drpc_key: bool,
    pub relay_port: u32,
}

pub const MAINNET_CHAIN_ID: u64 = 1;
pub const SEPOLIA_CHAIN_ID: u64 = 11_155_111;

pub const MAINNET: NetworkPolicy = NetworkPolicy {
    chain_id: MAINNET_CHAIN_ID,
    name: "mainnet",
    rpc_url: "https://lb.drpc.org/ogrpc?network=ethereum",
    rpc_authority: "lb.drpc.org:443",
    requires_drpc_key: true,
    relay_port: 9002,
};

pub const SEPOLIA: NetworkPolicy = NetworkPolicy {
    chain_id: SEPOLIA_CHAIN_ID,
    name: "sepolia",
    rpc_url: "https://rpc.sepolia.ethpandaops.io",
    rpc_authority: "rpc.sepolia.ethpandaops.io:443",
    requires_drpc_key: false,
    relay_port: 9003,
};

pub const NETWORKS: [NetworkPolicy; 2] = [MAINNET, SEPOLIA];

/// The policy for `chain_id`, or `None` when the chain is not supported.
pub fn network_for_chain(chain_id: u64) -> Option<&'static NetworkPolicy> {
    NETWORKS.iter().find(|network| network.chain_id == chain_id)
}

/// The network name for a supported chain, or `None`.
pub fn network_name(chain_id: u64) -> Option<&'static str> {
    network_for_chain(chain_id).map(|network| network.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_has_unique_chains_authorities_and_ports() {
        for (index, left) in NETWORKS.iter().enumerate() {
            for right in &NETWORKS[index + 1..] {
                assert_ne!(left.chain_id, right.chain_id);
                assert_ne!(left.rpc_authority, right.rpc_authority);
                assert_ne!(left.relay_port, right.relay_port);
                assert_ne!(left.name, right.name);
            }
            assert!(left.rpc_url.starts_with("https://"));
            let host = left.rpc_authority.strip_suffix(":443").unwrap();
            assert!(left.rpc_url[8..].starts_with(host));
            assert_ne!(left.relay_port, 9001, "9001 is the KMS relay");
        }
    }

    #[test]
    fn only_listed_chains_resolve() {
        assert_eq!(network_for_chain(1), Some(&MAINNET));
        assert_eq!(network_for_chain(11_155_111), Some(&SEPOLIA));
        for chain in [0, 5, 10, 17_000, 8453, 42_161, u64::MAX] {
            assert_eq!(network_for_chain(chain), None, "chain {chain}");
        }
        const { assert!(MAINNET.requires_drpc_key) };
        const { assert!(!SEPOLIA.requires_drpc_key) };
    }
}

use std::collections::BTreeMap;
use std::str::FromStr;
use usd8_settlement::Address;
use usd8_settlement::config::{BootstrapConfig, CONFIG_VERSION, LOG_RESULT_CAP, MAX_LOG_RANGE};

fn address(value: &str) -> Address {
    Address::from_str(value).unwrap()
}

fn valid_for(chain_id: u64) -> BootstrapConfig {
    BootstrapConfig::derived(
        chain_id,
        address("0x0000000000000000000000000000000000001000"),
        address("0x0000000000000000000000000000000000002000"),
        1,
        100,
        [
            (
                address("0x0000000000000000000000000000000000003000"),
                address("0x0000000000000000000000000000000000004000"),
            ),
            (
                address("0x0000000000000000000000000000000000005000"),
                address("0x0000000000000000000000000000000000006000"),
            ),
        ]
        .into_iter()
        .collect(),
        129_600,
    )
    .unwrap()
}

#[test]
fn derived_config_commitment_is_canonical_and_binds_the_job_chain() {
    assert_eq!(CONFIG_VERSION, "5.0.0");
    assert_eq!(MAX_LOG_RANGE, 1_000);
    assert_eq!(LOG_RESULT_CAP, 1_000);
    for (chain_id, expected_hash) in [
        (
            1_u64,
            "0xf4c864ca629a28b3755712eeec7a8a3c80be0bf5f1e6d8d8abaab4eb84674449",
        ),
        (
            11_155_111,
            "0x521c03162afdbe5901fb7beb3573bd835ad2233cf929ee02f16e7f3e2b7e0c2b",
        ),
    ] {
        let config = valid_for(chain_id);
        assert_eq!(config.chain_id, chain_id);
        let expected_json = format!(
            r#"{{"version":"5.0.0","chainId":"{chain_id}","registry":"0x0000000000000000000000000000000000001000","defiInsurance":"0x0000000000000000000000000000000000002000","boosterId":"1","boosterBoostBps":"100","assetUsdFeed":[["0x0000000000000000000000000000000000003000","0x0000000000000000000000000000000000004000"],["0x0000000000000000000000000000000000005000","0x0000000000000000000000000000000000006000"]],"maxOracleStaleness":"129600","maxLogRange":"1000","logResultCap":"1000"}}"#
        );
        assert_eq!(config.commitment_json().unwrap(), expected_json);
        assert_eq!(config.hash().unwrap(), expected_hash);
    }
}

#[test]
fn derived_config_rejects_chains_outside_the_network_table() {
    let registry = address("0x0000000000000000000000000000000000001000");
    let defi = address("0x0000000000000000000000000000000000002000");
    for chain_id in [0, 5, 17_000, 8_453] {
        assert!(matches!(
            BootstrapConfig::derived(chain_id, registry, defi, 1, 100, BTreeMap::new(), 1),
            Err(usd8_settlement::config::ConfigError::UnsupportedChain(id)) if id == chain_id
        ));
    }
}

#[test]
fn derived_config_rejects_invalid_onchain_state() {
    let registry = address("0x0000000000000000000000000000000000001000");
    let defi = address("0x0000000000000000000000000000000000002000");
    assert!(
        BootstrapConfig::derived(
            1,
            Address::from_bytes([0; 20]),
            defi,
            1,
            100,
            BTreeMap::new(),
            1
        )
        .is_err()
    );
    assert!(
        BootstrapConfig::derived(
            1,
            registry,
            Address::from_bytes([0; 20]),
            1,
            100,
            BTreeMap::new(),
            1
        )
        .is_err()
    );
    let custom = BootstrapConfig::derived(1, registry, defi, 2, 250, BTreeMap::new(), 1).unwrap();
    assert_eq!(custom.booster_id, 2);
    assert_eq!(custom.booster_boost_bps, 250);
    assert!(BootstrapConfig::derived(1, registry, defi, 1, 0, BTreeMap::new(), 1).is_err());
    assert!(
        BootstrapConfig::derived(
            1,
            registry,
            defi,
            1,
            u64::from(u16::MAX) + 1,
            BTreeMap::new(),
            1
        )
        .is_err()
    );
    assert!(BootstrapConfig::derived(1, registry, defi, 1, 100, BTreeMap::new(), 0).is_err());

    let feeds = [(
        address("0x0000000000000000000000000000000000003000"),
        Address::from_bytes([0; 20]),
    )]
    .into_iter()
    .collect();
    assert!(BootstrapConfig::derived(1, registry, defi, 1, 100, feeds, 1).is_err());
}

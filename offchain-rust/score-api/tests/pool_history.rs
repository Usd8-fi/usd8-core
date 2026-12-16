use alloy_primitives::{Address as AlloyAddress, LogData, U256};
use alloy_sol_types::{SolCall, SolEvent};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::str::FromStr;
use usd8_score_api::pool_history::{ICoverPoolHistory, TRAILING_WINDOW_SECONDS, pool_histories_at};
use usd8_settlement::Address;
use usd8_settlement::abi::IRegistry;
use usd8_settlement::chain::BlockAnchor;
use usd8_settlement::rpc::{Rpc, RpcError, RpcMetrics};

const REGISTRY: &str = "0x0000000000000000000000000000000000001000";
const POOL: &str = "0x0000000000000000000000000000000000005000";
const ASSET: &str = "0x0000000000000000000000000000000000006000";
const USER: &str = "0x0000000000000000000000000000000000000007";
const WINDOW_BLOCKS: u64 = TRAILING_WINDOW_SECONDS / 12;

struct PoolRpc {
    deploy_block: u64,
    expected_start: u64,
    logs: Vec<(u64, u64, LogData)>,
}

fn quantity(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

fn word<C: SolCall>(value: &C::Return) -> Value {
    json!(format!("0x{}", hex::encode(C::abi_encode_returns(value))))
}

#[async_trait]
impl Rpc for PoolRpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "eth_getBlockByNumber" => {
                let block = quantity(&params[0]);
                Ok(json!({
                    "number": format!("0x{block:x}"),
                    "timestamp": format!("0x{:x}", block * 12),
                    "hash": format!("0x{block:064x}")
                }))
            }
            "eth_getCode" => {
                let deployed = quantity(&params[1]) >= self.deploy_block;
                Ok(json!(if deployed { "0x6001" } else { "0x" }))
            }
            "eth_call" => {
                let to = params[0]["to"].as_str().unwrap().to_ascii_lowercase();
                let data = params[0]["data"].as_str().unwrap();
                let selector = hex::decode(&data[2..10]).unwrap();
                if to == REGISTRY {
                    assert_eq!(selector, IRegistry::coverPoolsCall::SELECTOR);
                    return Ok(word::<IRegistry::coverPoolsCall>(
                        &IRegistry::coverPoolsReturn {
                            assets: vec![AlloyAddress::from_str(ASSET).unwrap()],
                            poolAddrs: vec![AlloyAddress::from_str(POOL).unwrap()],
                        },
                    ));
                }
                assert_eq!(to, POOL);
                // Window-start state must be read at the window start, not the head.
                assert_eq!(quantity(&params[1]), self.expected_start);
                let selector: [u8; 4] = selector.try_into().unwrap();
                Ok(match selector {
                    ICoverPoolHistory::totalAssetsCall::SELECTOR => {
                        word::<ICoverPoolHistory::totalAssetsCall>(&U256::from(1_000u64))
                    }
                    ICoverPoolHistory::totalSupplyCall::SELECTOR => {
                        word::<ICoverPoolHistory::totalSupplyCall>(&U256::from(2_000u64))
                    }
                    ICoverPoolHistory::balanceOfCall::SELECTOR => {
                        word::<ICoverPoolHistory::balanceOfCall>(&U256::from(50u64))
                    }
                    ICoverPoolHistory::rewardRateCall::SELECTOR => {
                        word::<ICoverPoolHistory::rewardRateCall>(&7u128)
                    }
                    ICoverPoolHistory::periodFinishCall::SELECTOR => {
                        word::<ICoverPoolHistory::periodFinishCall>(&99u64)
                    }
                    other => panic!("unexpected selector {other:?}"),
                })
            }
            "eth_getLogs" => {
                let filter = &params[0];
                assert_eq!(
                    filter["address"].as_str().unwrap().to_ascii_lowercase(),
                    POOL
                );
                let (from, to) = (quantity(&filter["fromBlock"]), quantity(&filter["toBlock"]));
                Ok(Value::Array(
                    self.logs
                        .iter()
                        .filter(|(block, _, _)| (from..=to).contains(block))
                        .map(|(block, index, data)| {
                            json!({
                                "address": POOL,
                                "topics": data.topics().iter().map(|t| format!("{t:#x}")).collect::<Vec<_>>(),
                                "data": format!("0x{}", hex::encode(&data.data)),
                                "blockNumber": format!("0x{block:x}"),
                                "blockHash": format!("0x{block:064x}"),
                                "transactionHash": format!("0x{:064x}", block * 1000 + index),
                                "transactionIndex": "0x0",
                                "logIndex": format!("0x{index:x}"),
                                "removed": false
                            })
                        })
                        .collect(),
                ))
            }
            other => panic!("unexpected method {other}"),
        }
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

fn user() -> AlloyAddress {
    AlloyAddress::from_str(USER).unwrap()
}

fn sample_logs(first: u64) -> Vec<(u64, u64, LogData)> {
    vec![
        (
            first + 20,
            3,
            ICoverPoolHistory::RewardNotified {
                amount: U256::from(500u64),
                newRate: 9,
                newPeriodFinish: 777,
            }
            .encode_log_data(),
        ),
        (
            first + 10,
            1,
            ICoverPoolHistory::Deposit {
                sender: user(),
                owner: user(),
                assets: U256::from(300u64),
                shares: U256::from(600u64),
            }
            .encode_log_data(),
        ),
        (
            first + 10,
            2,
            ICoverPoolHistory::RedeemRequested {
                user: user(),
                shares: U256::from(40u64),
            }
            .encode_log_data(),
        ),
        (
            first + 30,
            0,
            ICoverPoolHistory::ExitEpochSettled {
                exitEpoch: 1,
                shares: U256::from(40u64),
                assets: U256::from(20u64),
            }
            .encode_log_data(),
        ),
        (
            first + 40,
            5,
            ICoverPoolHistory::ClaimPaid {
                to: user(),
                amount: U256::from(11u64),
            }
            .encode_log_data(),
        ),
    ]
}

fn reference(number: u64) -> BlockAnchor {
    BlockAnchor {
        number,
        timestamp: number * 12,
        hash: format!("0x{number:064x}"),
    }
}

#[tokio::test]
async fn reads_window_start_state_and_decodes_every_replay_event() {
    let head = 1_000_000;
    let start = head - WINDOW_BLOCKS;
    let mut logs = sample_logs(start);
    // At or before the window start: already part of the start-state reads.
    logs.push((
        start,
        0,
        ICoverPoolHistory::ClaimPaid {
            to: user(),
            amount: U256::from(1u64),
        }
        .encode_log_data(),
    ));
    let rpc = PoolRpc {
        deploy_block: 10,
        expected_start: start,
        logs,
    };
    let snapshot = pool_histories_at(
        &rpc,
        1,
        Address::from_str(REGISTRY).unwrap(),
        &reference(head),
        86_400,
    )
    .await
    .unwrap();
    assert_eq!(snapshot.reference_block, head.to_string());
    assert_eq!(snapshot.epoch, "86400");
    let pool = &snapshot.pools[0];
    assert_eq!(pool.address, POOL);
    assert_eq!(pool.start_block, start.to_string());
    assert_eq!(pool.start_timestamp, (start * 12).to_string());
    assert_eq!(
        (
            pool.total_assets.as_str(),
            pool.total_supply.as_str(),
            pool.escrow_shares.as_str(),
            pool.reward_rate.as_str(),
            pool.period_finish.as_str()
        ),
        ("1000", "2000", "50", "7", "99")
    );
    let summary = pool
        .events
        .iter()
        .map(|event| {
            (
                event.kind.as_str(),
                event.block_number.parse::<u64>().unwrap() - start,
                event.timestamp.parse::<u64>().unwrap(),
                event.assets.as_deref(),
                event.shares.as_deref(),
                event.rate.as_deref(),
                event.period_finish.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            (
                "deposit",
                10,
                (start + 10) * 12,
                Some("300"),
                Some("600"),
                None,
                None
            ),
            (
                "escrow",
                10,
                (start + 10) * 12,
                None,
                Some("40"),
                None,
                None
            ),
            (
                "reward",
                20,
                (start + 20) * 12,
                None,
                None,
                Some("9"),
                Some("777")
            ),
            (
                "exit",
                30,
                (start + 30) * 12,
                Some("20"),
                Some("40"),
                None,
                None
            ),
            ("claim", 40, (start + 40) * 12, Some("11"), None, None, None),
        ]
    );
    // The site reads these field names.
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["pools"][0]["events"][0]["type"], "deposit");
    assert_eq!(json["pools"][0]["escrowShares"], "50");
    assert!(json["pools"][0]["events"][0].get("rate").is_none());
}

#[tokio::test]
async fn starts_a_young_pool_at_its_first_block_with_code() {
    let head = 1_000_000;
    let deploy = head - 1_234;
    let rpc = PoolRpc {
        deploy_block: deploy,
        expected_start: deploy,
        logs: sample_logs(deploy),
    };
    let snapshot = pool_histories_at(
        &rpc,
        1,
        Address::from_str(REGISTRY).unwrap(),
        &reference(head),
        86_400,
    )
    .await
    .unwrap();
    assert_eq!(snapshot.pools[0].start_block, deploy.to_string());
    assert_eq!(snapshot.pools[0].events.len(), 5);
}

#[tokio::test]
async fn rejects_a_log_outside_the_requested_events() {
    let head = 1_000_000;
    let start = head - WINDOW_BLOCKS;
    let mut logs = sample_logs(start);
    logs.push((
        start + 50,
        0,
        LogData::new_unchecked(
            vec![alloy_primitives::B256::repeat_byte(1)],
            Default::default(),
        ),
    ));
    let rpc = PoolRpc {
        deploy_block: 10,
        expected_start: start,
        logs,
    };
    let error = pool_histories_at(
        &rpc,
        1,
        Address::from_str(REGISTRY).unwrap(),
        &reference(head),
        86_400,
    )
    .await
    .unwrap_err();
    // The RPC reader refuses it before decoding; nothing partial is returned.
    assert!(error.to_string().contains("requested topics"), "{error}");
}

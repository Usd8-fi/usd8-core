//! Incremental daily updates must carry the holding-window balance changes so the
//! published maturing schedule equals a cold calculation at the same block.
#[path = "../../tests/support/mod.rs"]
mod support;
use alloy_primitives::{Address as AlloyAddress, U256};
use alloy_sol_types::SolCall;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::str::FromStr;
use usd8_score_api::{ScoreNetwork, compute_incremental_score_at};
use usd8_settlement::Address;
use usd8_settlement::abi::{IDefiInsurance, IERC20, IRegistry};
use usd8_settlement::chain::BlockAnchor;
use usd8_settlement::rpc::{Rpc, RpcError, RpcMetrics};

const REGISTRY: &str = "0x0000000000000000000000000000000000001000";
const DEFI: &str = "0x0000000000000000000000000000000000002000";
const TOKEN: &str = "0x0000000000000000000000000000000000003000";
const ACCOUNT: &str = "0x000000000000000000000000000000000000a11c";
const OTHER: &str = "0x000000000000000000000000000000000000b0b0";
const TRANSFER_TOPIC: &str = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef";
const WAD: u128 = 1_000_000_000_000_000_000;
const HOLDING_BLOCKS: u64 = 300;

/// (block, from, to, whole tokens)
const TRANSFERS: [(u64, &str, &str, u128); 4] = [
    (150, OTHER, ACCOUNT, 20),
    (700, OTHER, ACCOUNT, 30),
    (950, ACCOUNT, OTHER, 10),
    (1_100, OTHER, ACCOUNT, 5),
];

fn alloy_address(value: &str) -> AlloyAddress {
    AlloyAddress::from_str(value).unwrap()
}

fn address(value: &str) -> Address {
    Address::from_str(value).unwrap()
}

fn encoded<C: SolCall>(value: &C::Return) -> Value {
    json!(format!("0x{}", hex::encode(C::abi_encode_returns(value))))
}

fn topic(account: &str) -> String {
    format!(
        "0x{:0>64}",
        account.trim_start_matches("0x").to_ascii_lowercase()
    )
}

fn hex_block(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

fn matches(expected: &Value, actual: &str) -> bool {
    match expected {
        Value::Null => true,
        Value::String(value) => value.eq_ignore_ascii_case(actual),
        Value::Array(options) => options.iter().any(|option| matches(option, actual)),
        _ => false,
    }
}

fn balance_at(block: u64) -> u128 {
    TRANSFERS
        .iter()
        .filter(|(at, ..)| *at <= block)
        .fold(0i128, |sum, (_, from, to, amount)| {
            let delta = *amount as i128 * WAD as i128;
            sum + if *to == ACCOUNT { delta } else { 0 } - if *from == ACCOUNT { delta } else { 0 }
        }) as u128
}

struct HistoryRpc;

#[async_trait]
impl Rpc for HistoryRpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "eth_chainId" => Ok(json!("0x1")),
            "eth_getBlockByNumber" => {
                let block = hex_block(&params[0]);
                Ok(
                    json!({ "number": format!("0x{block:x}"), "timestamp": format!("0x{:x}", block * 12), "hash": format!("0x{block:064x}") }),
                )
            }
            "eth_getLogs" => {
                let filter = &params[0];
                let (from, to) = (
                    hex_block(&filter["fromBlock"]),
                    hex_block(&filter["toBlock"]),
                );
                let topics = filter["topics"].as_array().cloned().unwrap_or_default();
                let logs: Vec<Value> = TRANSFERS
                    .iter()
                    .enumerate()
                    .filter(|(_, (block, ..))| *block >= from && *block <= to)
                    .filter(|(_, (_, sender, receiver, _))| {
                        let actual = [TRANSFER_TOPIC.to_owned(), topic(sender), topic(receiver)];
                        topics
                            .iter()
                            .enumerate()
                            .all(|(index, expected)| matches(expected, &actual[index]))
                    })
                    .map(|(index, (block, sender, receiver, amount))| {
                        json!({
                            "removed": false,
                            "address": filter["address"],
                            "topics": [TRANSFER_TOPIC, topic(sender), topic(receiver)],
                            "data": format!("0x{:064x}", amount * WAD),
                            "blockNumber": format!("0x{block:x}"),
                            "transactionHash": format!("0x{:064x}", index + 1),
                            "logIndex": "0x0",
                        })
                    })
                    .collect();
                Ok(Value::Array(logs))
            }
            "eth_call" => support::dispatch(&params, |params| {
                let call = &params[0];
                let to = call["to"].as_str().unwrap();
                let data = call["data"].as_str().unwrap();
                match (to, &data[..10]) {
                    (REGISTRY, "0xa4119c10") => Ok(encoded::<IRegistry::defiInsuranceCall>(
                        &alloy_address(DEFI),
                    )),
                    (DEFI, "0xcbeee318") => Ok(encoded::<IDefiInsurance::settlementParamsCall>(
                        &IDefiInsurance::settlementParamsReturn {
                            twapLookbackBlocks: 300,
                            minHoldingRequired: HOLDING_BLOCKS,
                            sampleStepBlocks: 25,
                        },
                    )),
                    (REGISTRY, "0x3aaa0b0c") => {
                        Ok(encoded::<IRegistry::getScoredTokensCall>(&vec![
                            alloy_address(TOKEN),
                        ]))
                    }
                    (REGISTRY, "0x99e54713") => {
                        Ok(encoded::<IRegistry::getScoredRateHistoryCall>(&vec![
                            IRegistry::RatePoint {
                                fromBlock: 1,
                                rate: 416_666_666_666_666,
                            },
                            IRegistry::RatePoint {
                                fromBlock: 900,
                                rate: 833_333_333_333_333,
                            },
                        ]))
                    }
                    (TOKEN, "0x313ce567") => Ok(encoded::<IERC20::decimalsCall>(&18)),
                    (TOKEN, "0x70a08231") => Ok(encoded::<IERC20::balanceOfCall>(&U256::from(
                        balance_at(hex_block(&params[1])),
                    ))),
                    (REGISTRY, "0xf7e2a75c") => {
                        Ok(encoded::<IRegistry::scoreSpentCall>(&U256::ZERO))
                    }
                    (_, selector) => panic!("unexpected eth_call to {to} selector {selector}"),
                }
            }),
            _ => panic!("unexpected RPC method {method}"),
        }
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

fn anchor(number: u64) -> BlockAnchor {
    BlockAnchor {
        number,
        timestamp: number * 12,
        hash: format!("0x{number:064x}"),
    }
}

fn network() -> ScoreNetwork {
    ScoreNetwork {
        chain_id: 1,
        name: "test".into(),
    }
}

#[tokio::test]
async fn incremental_update_carries_window_events_and_matches_a_cold_schedule() {
    let rpc = HistoryRpc;
    let (first, checkpoint) = compute_incremental_score_at(
        &rpc,
        &network(),
        address(REGISTRY),
        address(ACCOUNT),
        anchor(1_000),
        None,
    )
    .await
    .unwrap();
    // Window (700, 1000]: the withdrawal at 950 and the rate change at 900.
    let first_blocks: Vec<_> = first
        .maturing_schedule
        .iter()
        .map(|p| p.from_block.as_str())
        .collect();
    assert_eq!(first_blocks, vec!["700", "900", "950"]);
    assert_eq!(
        first.maturing_schedule[0].score_per_second,
        first.maturing_score_per_second
    );
    assert_eq!(
        first.maturing_schedule.last().unwrap().score_per_second,
        first.gross_score_per_second
    );

    // Next day, cutoff 900: the incremental replay only fetches (1000, 1200], so
    // the 950 withdrawal must come from the carried window events.
    let (incremental, incremental_checkpoint) = compute_incremental_score_at(
        &rpc,
        &network(),
        address(REGISTRY),
        address(ACCOUNT),
        anchor(1_200),
        Some(checkpoint),
    )
    .await
    .unwrap();
    let (cold, cold_checkpoint) = compute_incremental_score_at(
        &rpc,
        &network(),
        address(REGISTRY),
        address(ACCOUNT),
        anchor(1_200),
        None,
    )
    .await
    .unwrap();

    assert!(!incremental.maturing_schedule.is_empty());
    assert_eq!(incremental.maturing_schedule, cold.maturing_schedule);
    assert_eq!(
        incremental_checkpoint.window_events,
        cold_checkpoint.window_events
    );
    assert_eq!(
        incremental.matured_gross_earned_score,
        cold.matured_gross_earned_score
    );
    let blocks: Vec<_> = incremental
        .maturing_schedule
        .iter()
        .map(|p| p.from_block.as_str())
        .collect();
    assert_eq!(blocks, vec!["900", "950", "1100"]);
    let window_blocks: Vec<_> = incremental_checkpoint
        .window_events
        .iter()
        .map(|e| e.block.as_str())
        .collect();
    assert_eq!(window_blocks, vec!["950", "1100"]);
}

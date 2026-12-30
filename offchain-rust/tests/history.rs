use alloy_primitives::{Address as AlloyAddress, U256};
use alloy_sol_types::{SolCall, SolEvent};
use async_trait::async_trait;
use num_bigint::BigUint;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use usd8_settlement::Address;
use usd8_settlement::abi::{IDefiInsurance, IERC20, IERC1155};
use usd8_settlement::chain::{
    ChainError, erc20_balance_history, min_balances_over, min_erc1155_balances_over,
    read_input_events,
};
use usd8_settlement::rpc::{Rpc, RpcError, RpcMetrics};

mod support;

const DEFI: &str = "0x0000000000000000000000000000000000002000";
const TOKEN: &str = "0x0000000000000000000000000000000000003000";
const BOOSTER: &str = "0x0000000000000000000000000000000000004000";
const USER: &str = "0x0000000000000000000000000000000000005000";
const OTHER: &str = "0x0000000000000000000000000000000000006000";

fn aa(value: &str) -> AlloyAddress {
    AlloyAddress::from_str(value).unwrap()
}

fn ka(value: &str) -> Address {
    Address::from_str(value).unwrap()
}

fn event_log<E: SolEvent>(address: &str, event: &E, block: u64, index: u64) -> Value {
    let encoded = event.encode_log_data();
    json!({
        "address": address,
        "topics": encoded.topics().iter().map(|topic| format!("{topic:#x}")).collect::<Vec<_>>(),
        "data": format!("0x{}", hex::encode(encoded.data.as_ref())),
        "blockNumber": format!("0x{block:x}"),
        "transactionHash": format!("0x{:064x}", index + 1),
        "logIndex": format!("0x{index:x}"),
        "removed": false
    })
}

#[derive(Clone)]
struct HistoryRpc {
    logs: Arc<Vec<Value>>,
    balances: Arc<HashMap<(String, u64), U256>>,
}

fn topic_matches(filter: &Value, topic: &Value) -> bool {
    if filter.is_null() {
        true
    } else if let Some(expected) = filter.as_str() {
        topic
            .as_str()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
    } else if let Some(options) = filter.as_array() {
        options.iter().any(|option| topic_matches(option, topic))
    } else {
        false
    }
}

#[async_trait]
impl Rpc for HistoryRpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "eth_getLogs" => {
                let filter = &params[0];
                let address = filter["address"].as_str().unwrap();
                let from = u64::from_str_radix(
                    filter["fromBlock"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("0x"),
                    16,
                )
                .unwrap();
                let to = u64::from_str_radix(
                    filter["toBlock"].as_str().unwrap().trim_start_matches("0x"),
                    16,
                )
                .unwrap();
                let requested_topics = filter["topics"].as_array().cloned().unwrap_or_default();
                Ok(Value::Array(
                    self.logs
                        .iter()
                        .filter(|log| {
                            let block = u64::from_str_radix(
                                log["blockNumber"]
                                    .as_str()
                                    .unwrap()
                                    .trim_start_matches("0x"),
                                16,
                            )
                            .unwrap();
                            address.eq_ignore_ascii_case(log["address"].as_str().unwrap())
                                && block >= from
                                && block <= to
                                && requested_topics.iter().enumerate().all(|(index, wanted)| {
                                    log["topics"]
                                        .get(index)
                                        .is_some_and(|actual| topic_matches(wanted, actual))
                                })
                        })
                        .cloned()
                        .collect(),
                ))
            }
            "eth_call" => {
                let address = params[0]["to"].as_str().unwrap().to_ascii_lowercase();
                let block =
                    u64::from_str_radix(params[1].as_str().unwrap().trim_start_matches("0x"), 16)
                        .unwrap();
                let value = self
                    .balances
                    .get(&(address, block))
                    .copied()
                    .ok_or_else(|| RpcError::JsonRpc {
                        code: -32000,
                        message: "missing balance".to_owned(),
                    })?;
                Ok(json!(format!(
                    "0x{}",
                    hex::encode(IERC20::balanceOfCall::abi_encode_returns(&value))
                )))
            }
            _ => panic!("unexpected method {method}"),
        }
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

fn rpc(logs: Vec<Value>, balances: &[((&str, u64), u64)]) -> HistoryRpc {
    HistoryRpc {
        logs: Arc::new(logs),
        balances: Arc::new(
            balances
                .iter()
                .map(|((address, block), value)| {
                    ((address.to_ascii_lowercase(), *block), U256::from(*value))
                })
                .collect(),
        ),
    }
}

#[derive(Clone)]
struct BatchHistoryRpc {
    balances: Arc<HashMap<(Address, u64), U256>>,
    log_calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl Rpc for BatchHistoryRpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "eth_getLogs" => {
                *self.log_calls.lock().unwrap() += 1;
                Ok(Value::Array(Vec::new()))
            }
            "eth_call" => support::dispatch(&params, |params| {
                let data = params[0]["data"].as_str().unwrap();
                let call = IERC20::balanceOfCall::abi_decode(
                    &hex::decode(data.trim_start_matches("0x")).unwrap(),
                )
                .unwrap();
                let account = Address::from_str(&format!("{:#x}", call.account)).unwrap();
                let block =
                    u64::from_str_radix(params[1].as_str().unwrap().trim_start_matches("0x"), 16)
                        .unwrap();
                let value = self.balances.get(&(account, block)).copied().unwrap();
                Ok(json!(format!(
                    "0x{}",
                    hex::encode(IERC20::balanceOfCall::abi_encode_returns(&value))
                )))
            }),
            _ => panic!("unexpected method {method}"),
        }
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

#[tokio::test]
async fn incident_events_include_only_member_cancellations_in_chain_order() {
    let logs = vec![
        event_log(
            DEFI,
            &IDefiInsurance::ClaimRegistered {
                claimId: U256::from(1),
                incidentId: U256::from(9),
                user: aa(USER),
                insuredTokenAmount: 100,
                scoreToSpend: U256::from(40),
                boosterAmount: U256::from(2),
            },
            11,
            0,
        ),
        event_log(
            DEFI,
            &IDefiInsurance::ClaimRegistered {
                claimId: U256::from(2),
                incidentId: U256::from(9),
                user: aa(OTHER),
                insuredTokenAmount: 50,
                scoreToSpend: U256::from(20),
                boosterAmount: U256::ZERO,
            },
            12,
            1,
        ),
        event_log(
            DEFI,
            &IDefiInsurance::ClaimCancelled {
                claimId: U256::from(777),
                user: aa(OTHER),
            },
            12,
            2,
        ),
        event_log(
            DEFI,
            &IDefiInsurance::ClaimCancelled {
                claimId: U256::from(2),
                user: aa(OTHER),
            },
            13,
            3,
        ),
    ];
    let (events, metrics) =
        read_input_events(&rpc(logs, &[]), ka(DEFI), &BigUint::from(9u8), 10, 14, 1000)
            .await
            .unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].claim_id, BigUint::from(1u8));
    assert_eq!(events[1].claim_id, BigUint::from(2u8));
    assert_eq!(events[2].claim_id, BigUint::from(2u8));
    assert_eq!(events[2].block_number, 13);
    assert_eq!(metrics.requests, 2);
}

#[tokio::test]
async fn erc20_minimum_nets_self_transfer_and_reconciles_endpoint() {
    let logs = vec![
        event_log(
            TOKEN,
            &IERC20::Transfer {
                from: aa(USER),
                to: aa(OTHER),
                value: U256::from(20),
            },
            11,
            0,
        ),
        event_log(
            TOKEN,
            &IERC20::Transfer {
                from: aa(OTHER),
                to: aa(USER),
                value: U256::from(10),
            },
            12,
            1,
        ),
        event_log(
            TOKEN,
            &IERC20::Transfer {
                from: aa(USER),
                to: aa(USER),
                value: U256::from(50),
            },
            13,
            2,
        ),
    ];
    let (minimums, metrics) = min_balances_over(
        &rpc(logs, &[((TOKEN, 10), 100), ((TOKEN, 13), 90)]),
        ka(TOKEN),
        &BTreeSet::from([ka(USER)]),
        10,
        13,
        1000,
    )
    .await
    .unwrap();
    assert_eq!(minimums[&ka(USER)], BigUint::from(80u8));
    assert_eq!(metrics.requests, 2);
}

#[tokio::test]
async fn erc20_endpoint_mismatch_fails_closed() {
    let logs = vec![event_log(
        TOKEN,
        &IERC20::Transfer {
            from: aa(USER),
            to: aa(OTHER),
            value: U256::from(20),
        },
        11,
        0,
    )];
    let error = min_balances_over(
        &rpc(logs, &[((TOKEN, 10), 100), ((TOKEN, 11), 81)]),
        ka(TOKEN),
        &BTreeSet::from([ka(USER)]),
        10,
        11,
        1000,
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unsupported token balance semantics")
    );
}

#[tokio::test]
async fn eligibility_log_requests_scale_by_topic_batches_not_claim_count() {
    let accounts = (1u64..=65)
        .map(|value| Address::from_str(&format!("0x{value:040x}")).unwrap())
        .collect::<BTreeSet<_>>();
    let balances = accounts
        .iter()
        .flat_map(|account| {
            [(10, U256::from(100)), (20, U256::from(100))]
                .into_iter()
                .map(move |(block, value)| ((*account, block), value))
        })
        .collect();
    let rpc = BatchHistoryRpc {
        balances: Arc::new(balances),
        log_calls: Arc::new(Mutex::new(0)),
    };

    let (minimums, metrics) = min_balances_over(&rpc, ka(TOKEN), &accounts, 10, 20, 1_000)
        .await
        .unwrap();

    assert_eq!(minimums.len(), 65);
    assert!(
        minimums
            .values()
            .all(|value| value == &BigUint::from(100u8))
    );
    assert_eq!(*rpc.log_calls.lock().unwrap(), 4);
    assert_eq!(metrics.requests, 4);
}

#[tokio::test]
async fn erc1155_minimum_handles_batch_and_self_transfer() {
    let logs = vec![
        event_log(
            BOOSTER,
            &IERC1155::TransferBatch {
                operator: aa(OTHER),
                from: aa(USER),
                to: aa(OTHER),
                // The same id may appear more than once in a batch.
                ids: vec![U256::from(1), U256::from(2), U256::from(1)],
                values: vec![U256::from(1), U256::from(99), U256::from(1)],
            },
            11,
            0,
        ),
        event_log(
            BOOSTER,
            &IERC1155::TransferSingle {
                operator: aa(OTHER),
                from: aa(USER),
                to: aa(USER),
                id: U256::from(1),
                value: U256::from(5),
            },
            12,
            1,
        ),
        event_log(
            BOOSTER,
            &IERC1155::TransferSingle {
                operator: aa(OTHER),
                from: aa(OTHER),
                to: aa(USER),
                id: U256::from(1),
                value: U256::from(1),
            },
            13,
            2,
        ),
    ];
    let (minimums, metrics) = min_erc1155_balances_over(
        &rpc(logs, &[((BOOSTER, 10), 3), ((BOOSTER, 13), 2)]),
        ka(BOOSTER),
        &BTreeSet::from([ka(USER)]),
        &BigUint::from(1u8),
        10,
        13,
        1000,
    )
    .await
    .unwrap();
    assert_eq!(minimums[&ka(USER)], BigUint::from(1u8));
    assert_eq!(metrics.requests, 1);
}

/// Booster ledger for many holders. `drop_wide` loses one log from every wide response, as a
/// faulty provider would; `drop_always` loses it at every range.
#[derive(Clone)]
struct BoosterRpc {
    start: Arc<HashMap<Address, u64>>,
    transfers: Arc<Vec<(u64, Address, Address, u64)>>,
    drop_wide: bool,
    drop_always: bool,
    log_calls: Arc<Mutex<Vec<(u64, u64)>>>,
    eth_calls: Arc<Mutex<usize>>,
}

impl BoosterRpc {
    fn balance(&self, account: Address, block: u64) -> u64 {
        self.transfers.iter().filter(|(at, ..)| *at <= block).fold(
            self.start.get(&account).copied().unwrap_or(0),
            |balance, (_, from, to, value)| {
                balance + if *to == account { *value } else { 0 }
                    - if *from == account { *value } else { 0 }
            },
        )
    }
}

#[async_trait]
impl Rpc for BoosterRpc {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let number = |value: &Value| {
            u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
        };
        match method {
            "eth_getLogs" => {
                let (from, to) = (
                    number(&params[0]["fromBlock"]),
                    number(&params[0]["toBlock"]),
                );
                self.log_calls.lock().unwrap().push((from, to));
                assert_eq!(params[0]["topics"].as_array().unwrap().len(), 1);
                let mut logs = self
                    .transfers
                    .iter()
                    .enumerate()
                    .filter(|(_, (block, ..))| (from..=to).contains(block))
                    .map(|(index, (block, sender, receiver, value))| {
                        event_log(
                            BOOSTER,
                            &IERC1155::TransferSingle {
                                operator: aa(OTHER),
                                from: aa(&sender.to_string()),
                                to: aa(&receiver.to_string()),
                                id: U256::from(1),
                                value: U256::from(*value),
                            },
                            *block,
                            index as u64,
                        )
                    })
                    .collect::<Vec<_>>();
                if self.drop_always || (self.drop_wide && to - from + 1 > 1_000) {
                    logs.pop();
                }
                Ok(Value::Array(logs))
            }
            "eth_call" => {
                *self.eth_calls.lock().unwrap() += 1;
                support::dispatch(&params, |params| {
                    let data = params[0]["data"].as_str().unwrap();
                    let call =
                        IERC1155::balanceOfCall::abi_decode(&hex::decode(&data[2..]).unwrap())
                            .unwrap();
                    let account = ka(&format!("{:#x}", call.account));
                    let balance = self.balance(account, number(&params[1]));
                    Ok(json!(format!("0x{balance:064x}")))
                })
            }
            _ => panic!("unexpected method {method}"),
        }
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

fn holder(index: u64) -> Address {
    Address::from_str(&format!("0x{:040x}", 0x1000 + index)).unwrap()
}

/// Every holder already owns one booster before the window (so skipping zero balances would
/// not help) and most move theirs out and back.
fn booster_rpc(holders: u64) -> (BoosterRpc, BTreeSet<Address>) {
    let accounts = (0..holders).map(holder).collect::<BTreeSet<_>>();
    let transfers = (0..holders)
        .filter(|index| index % 3 != 0)
        .flat_map(|index| {
            [
                (20 + index, holder(index), ka(OTHER), 1),
                (30_000 + index, ka(OTHER), holder(index), 1),
            ]
        })
        .collect::<Vec<_>>();
    let mut transfers = transfers;
    transfers.sort_by_key(|(block, ..)| *block);
    let rpc = BoosterRpc {
        start: Arc::new(accounts.iter().map(|account| (*account, 1)).collect()),
        transfers: Arc::new(transfers),
        drop_wide: false,
        drop_always: false,
        log_calls: Arc::new(Mutex::new(Vec::new())),
        eth_calls: Arc::new(Mutex::new(0)),
    };
    (rpc, accounts)
}

#[tokio::test]
async fn booster_check_cost_does_not_grow_with_the_number_of_claims() {
    for holders in [1u64, 60, 500] {
        let (rpc, accounts) = booster_rpc(holders);
        let (minimums, metrics) = min_erc1155_balances_over(
            &rpc,
            ka(BOOSTER),
            &accounts,
            &BigUint::from(1u8),
            10,
            50_410,
            100_000,
        )
        .await
        .unwrap();
        assert_eq!(minimums.len() as u64, holders);
        for index in 0..holders {
            assert_eq!(
                minimums[&holder(index)],
                BigUint::from(u8::from(index % 3 == 0)),
                "holder {index}"
            );
        }
        // One query covers every holder. Its blocks are divided only to limit memory, to
        // 20 million (holder, block) pairs at a time.
        let ranges = match holders {
            500 => vec![(11, 40_010), (40_011, 50_410)],
            _ => vec![(11, 50_410)],
        };
        let queries = ranges.len() as u64;
        assert_eq!(metrics.requests, queries, "{holders} holders");
        assert_eq!(*rpc.log_calls.lock().unwrap(), ranges);
        // Balances at the start and after each range, 64 per batch. This was 206 requests
        // per claim.
        assert_eq!(
            *rpc.eth_calls.lock().unwrap() as u64,
            (1 + queries) * holders.div_ceil(64)
        );
    }
}

#[tokio::test]
async fn silently_dropped_logs_are_rescanned_once_then_fail_closed() {
    let (mut rpc, accounts) = booster_rpc(60);
    rpc.drop_wide = true;
    let read = |rpc: BoosterRpc| {
        let accounts = accounts.clone();
        async move {
            min_erc1155_balances_over(
                &rpc,
                ka(BOOSTER),
                &accounts,
                &BigUint::from(1u8),
                10,
                50_410,
                100_000,
            )
            .await
        }
    };
    let (minimums, metrics) = read(rpc.clone()).await.unwrap();
    assert_eq!(minimums[&holder(3)], BigUint::from(1u8));
    assert_eq!(minimums[&holder(4)], BigUint::from(0u8));
    assert_eq!(metrics.requests, 51);
    assert_eq!(rpc.log_calls.lock().unwrap().len(), 1 + 51);

    rpc.drop_always = true;
    rpc.log_calls.lock().unwrap().clear();
    assert!(matches!(
        read(rpc.clone()).await.unwrap_err(),
        ChainError::BalanceReplayMismatch { .. } | ChainError::ReplayUnderflow { .. }
    ));
    assert_eq!(rpc.log_calls.lock().unwrap().len(), 1 + 51);
}

/// A token whose transfers and balances agree. Log queries that touch a `hidden` block are
/// refused, as a provider does when a block holds more logs than it returns.
#[derive(Default)]
struct LedgerRpc {
    booster: bool,
    /// Every balance by the block that set it.
    balances: BTreeMap<Address, BTreeMap<u64, u64>>,
    transfers: Vec<(u64, Address, Address, u64)>,
    hidden: BTreeSet<u64>,
    /// Refuse only the outgoing transfers of a hidden block.
    outgoing_only: bool,
    /// Whether JSON-RPC batches work: never, for the first half of the blocks, or always.
    batches: u64,
    last: u64,
    balance_blocks: Mutex<BTreeSet<u64>>,
}

impl LedgerRpc {
    fn balance(&self, account: Address, block: u64) -> u64 {
        let balances = self.balances.get(&account);
        balances
            .and_then(|balances| balances.range(..=block).next_back())
            .map_or(0, |(_, balance)| *balance)
    }

    /// Transfers must be added in chain order.
    fn transfer(&mut self, block: u64, from: Address, to: Address, value: u64) {
        let left = self.balance(from, block) - value;
        self.balances.entry(from).or_default().insert(block, left);
        let total = self.balance(to, block) + value;
        self.balances.entry(to).or_default().insert(block, total);
        self.transfers.push((block, from, to, value));
    }
}

#[async_trait]
impl Rpc for LedgerRpc {
    async fn batch_request(
        &self,
        method: &str,
        params: Vec<Value>,
    ) -> Result<Vec<Value>, RpcError> {
        let block = u64::from_str_radix(&params[0][1].as_str().unwrap()[2..], 16).unwrap();
        if self.batches == 0 || (self.batches == 1 && block > self.last / 2) {
            return Err(RpcError::JsonRpc {
                code: -32_000,
                message: "batch member failed".to_owned(),
            });
        }
        let mut answers = Vec::new();
        for params in params {
            answers.push(self.request(method, params).await?);
        }
        Ok(answers)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let number = |value: &Value| {
            u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
        };
        if method == "eth_call" {
            return support::dispatch(&params, |params| {
                let data = hex::decode(&params[0]["data"].as_str().unwrap()[2..]).unwrap();
                let account = if self.booster {
                    IERC1155::balanceOfCall::abi_decode(&data).unwrap().account
                } else {
                    IERC20::balanceOfCall::abi_decode(&data).unwrap().account
                };
                let block = number(&params[1]);
                self.balance_blocks.lock().unwrap().insert(block);
                let balance = self.balance(ka(&format!("{account:#x}")), block);
                Ok(json!(format!("0x{balance:064x}")))
            });
        }
        assert_eq!(method, "eth_getLogs");
        let range = number(&params[0]["fromBlock"])..=number(&params[0]["toBlock"]);
        let topics = params[0]["topics"].as_array().unwrap();
        let served = self.outgoing_only && topics[1].is_null();
        if !served && self.hidden.range(range.clone()).next().is_some() {
            return Err(RpcError::JsonRpc {
                code: -32_602,
                message: "query returns too many logs, narrow your filter: 20000".to_owned(),
            });
        }
        Ok(self
            .transfers
            .iter()
            .enumerate()
            .filter(|(_, (block, ..))| range.contains(block))
            .map(|(index, (block, from, to, value))| {
                let (from, to) = (aa(&from.to_string()), aa(&to.to_string()));
                let value = U256::from(*value);
                if self.booster {
                    let event = IERC1155::TransferSingle {
                        operator: from,
                        from,
                        to,
                        id: U256::from(1),
                        value,
                    };
                    event_log(BOOSTER, &event, *block, index as u64)
                } else {
                    let event = IERC20::Transfer { from, to, value };
                    event_log(TOKEN, &event, *block, index as u64)
                }
            })
            .filter(|log| {
                topics
                    .iter()
                    .enumerate()
                    .all(|(index, wanted)| topic_matches(wanted, &log["topics"][index]))
            })
            .collect())
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

fn random(state: &mut u64, below: u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state % below
}

/// Whatever blocks the provider refuses, the lowest balances and the score are those of a
/// plain block-by-block count.
#[tokio::test]
async fn hidden_blocks_never_change_the_result() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for round in 0..40 {
        // Spread out, a history has ranges both above and below the 1,000 blocks at which
        // the reader turns to balances. More than 192 holders are read in several groups.
        let (holders, spread) = [(80, 1), (400, 1), (4, 40)][round % 3];
        let holders = 1 + random(&mut seed, holders);
        let last = (20 + random(&mut seed, 200)) * spread;
        let accounts = (0..holders).map(holder).collect::<BTreeSet<_>>();
        let mut rpc = LedgerRpc {
            booster: round % 4 == 0,
            balances: (0..holders + 5)
                .map(|index| (holder(index), [(0, random(&mut seed, 50))].into()))
                .collect(),
            batches: random(&mut seed, 3),
            last,
            ..LedgerRpc::default()
        };
        let mut block = 0;
        while block <= last {
            // Holders 0..holders are tracked, the next five are strangers.
            let from = holder(random(&mut seed, holders + 5));
            let to = holder(random(&mut seed, holders + 5));
            let value = random(&mut seed, rpc.balance(from, last) + 1);
            rpc.transfer(block, from, to, value);
            block += random(&mut seed, 3 * spread);
        }
        let hidden = random(&mut seed, 1 + last / spread);
        rpc.hidden = (0..hidden).map(|_| 1 + random(&mut seed, last)).collect();

        let first = random(&mut seed, 10);
        let range = [64, 1_500, 100_000][round % 5 % 3];
        let changed = rpc
            .transfers
            .iter()
            .map(|(block, ..)| *block)
            .filter(|block| (first + 1..=last).contains(block))
            .collect::<BTreeSet<_>>();
        let balance = |account, block| BigUint::from(rpc.balance(account, block));
        let expected = accounts
            .iter()
            .map(|account| {
                let blocks = changed.iter().copied().chain([first]);
                (
                    *account,
                    blocks.map(|block| balance(*account, block)).min().unwrap(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let (minimums, _) = if rpc.booster {
            let id = BigUint::from(1u8);
            min_erc1155_balances_over(&rpc, ka(BOOSTER), &accounts, &id, first, last, range).await
        } else {
            min_balances_over(&rpc, ka(TOKEN), &accounts, first, last, range).await
        }
        .unwrap();
        assert_eq!(minimums, expected, "round {round}");

        if !rpc.booster {
            let start = accounts
                .iter()
                .map(|account| (*account, balance(*account, first)))
                .collect();
            let history = erc20_balance_history(&rpc, ka(TOKEN), &start, first, last, range)
                .await
                .unwrap();
            for account in &accounts {
                let expected = changed
                    .iter()
                    .map(|block| (*block, balance(*account, *block)))
                    .filter(|(block, after)| *after != balance(*account, block - 1))
                    .collect::<Vec<_>>();
                assert_eq!(history.balances[account], expected, "round {round}");
            }
        }
    }
}

/// Only what is left at the end of a block counts, for stuffed and for normal blocks.
#[tokio::test]
async fn a_dip_inside_one_block_does_not_count_and_a_dip_across_blocks_does() {
    let (user, other) = (ka(USER), ka(OTHER));
    for hidden in [BTreeSet::new(), BTreeSet::from([12, 14])] {
        for (transfers, expected) in [
            (vec![(12, user, other, 100), (12, other, user, 100)], 100u8),
            (vec![(13, user, other, 30), (14, other, user, 30)], 70),
        ] {
            let mut rpc = LedgerRpc {
                balances: [(user, [(0, 100)].into())].into(),
                hidden: hidden.clone(),
                batches: 2,
                last: 20,
                ..LedgerRpc::default()
            };
            for (block, from, to, value) in transfers {
                rpc.transfer(block, from, to, value);
            }
            let accounts = BTreeSet::from([user, other]);
            let (minimums, _) = min_balances_over(&rpc, ka(TOKEN), &accounts, 10, 20, 1_000)
                .await
                .unwrap();
            assert_eq!(minimums[&user], expected.into());
            assert_eq!(minimums[&other], 0u8.into());
            // Without a refusal, balances are read at both ends only.
            let blocks = rpc.balance_blocks.lock().unwrap();
            let between = if hidden.is_empty() { 0 } else { 9 };
            assert_eq!(blocks.len(), 2 + between);
        }
    }
}

/// Around a refused block the balances count, not whatever part of the logs did arrive.
#[tokio::test]
async fn balances_replace_the_logs_of_unread_blocks_and_only_of_those() {
    let (user, other) = (ka(USER), ka(OTHER));
    // The 10,000 blocks from 11 are split into ranges of 1,000: 1,011 to 2,010 and 5,011 to
    // 6,010 are read as balances, everything else from logs.
    let mut rpc = LedgerRpc {
        balances: [(user, [(0, 100)].into()), (other, [(0, 40)].into())].into(),
        hidden: BTreeSet::from([1_500, 5_500]),
        outgoing_only: true,
        batches: 2,
        ..LedgerRpc::default()
    };
    // In and out again: only the incoming half of it is in the logs.
    rpc.transfer(1_700, other, user, 40);
    rpc.transfer(1_700, user, other, 40);
    // Out in a block read from logs, back in the first block read as a balance again.
    rpc.transfer(2_500, user, other, 30);
    rpc.transfer(5_011, other, user, 30);
    let start = [(user, 100u8.into()), (other, 40u8.into())].into();
    let history = erc20_balance_history(&rpc, ka(TOKEN), &start, 10, 10_010, 100_000)
        .await
        .unwrap();
    let expected = |left: u8, back: u8| vec![(2_500, left.into()), (5_011, back.into())];
    assert_eq!(history.balances[&user], expected(70, 100));
    assert_eq!(history.balances[&other], expected(70, 40));
    assert_eq!(rpc.balance_blocks.lock().unwrap().len(), 2_000 + 1);
}

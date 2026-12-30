//! Local synthetic chain for load and attack tests. It serves JSON-RPC on 127.0.0.1 with one
//! incident ready to settle, at mainnet-like block heights and response sizes. Nothing here
//! talks to a real network.
//!
//! cargo run --release --example attack_chain -- PORT CLAIMS LATENCY_MS [FAKE] [JUNK] [GAS_LIMIT]
//!
//! CLAIMS     claimants, each holding the insured token, two scored tokens and one booster
//!            that was already in the wallet before the holding window
//! FAKE       zero-value scored-token transfers to the first claimant, all in one block
//! JUNK       empty events from an unrelated contract in that same block
//!
//! Like paid dRPC, `eth_getLogs` refuses more than 20,000 results. Then run:
//!
//! usd8-settlement compute_settlement 7 --registry 0x0000000000000000000000000000000000001000 \
//!   --rpc-url http://127.0.0.1:PORT --no-drpc-key --bulk-score

use alloy_primitives::{Address as Evm, Bytes, I256, U256, aliases::U80};
use alloy_sol_types::{SolCall, SolEvent};
use num_bigint::BigUint;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use usd8_settlement::abi::{
    IAggregatorV3, IDefiInsurance, IERC20, IERC1155, IMulticall3, IRegistry, ISingleAssetCoverPool,
};
use usd8_settlement::{Address, ClaimEvent, EventKind, claim_set_hash};

const REGISTRY: u64 = 0x1000;
const DEFI: u64 = 0x2000;
const INSURED: u64 = 0x3000;
const SCORED: [u64; 2] = [0x4000, 0x4001];
const ASSET: u64 = 0x5000;
const POOL: u64 = 0x6000;
const FEED: u64 = 0x7000;
const ORACLE: u64 = 0x7001;
const BOOSTER: u64 = 0x8000;
const ATTACKER: u64 = 0x9000;
const JUNK: u64 = 0x9001;
const CLAIMANT: u64 = 0x10_0000;

const SCORING_START: u64 = 26_211_065;
const REFERENCE: u64 = 26_700_000;
const OPEN: u64 = 26_701_000;
const DEADLINE: u64 = 26_722_600; // three days of 12 s blocks after opening
const HEAD: u64 = 26_723_000;
const STUFFED: u64 = 26_400_123;
const HOLDING: u64 = 50_400;
const WAD: u128 = 1_000_000_000_000_000_000;
const RESULT_LIMIT: usize = 20_000;

fn evm(value: u64) -> Evm {
    Evm::left_padding_from(&value.to_be_bytes())
}

fn low(address: Evm) -> u64 {
    u64::from_be_bytes(address.0[12..].try_into().unwrap())
}

fn timestamp(block: u64) -> u64 {
    1_700_000_000 + (block - 20_000_000) * 12
}

fn block_hash(block: u64) -> String {
    format!("0x{block:064x}")
}

fn number(value: &Value) -> u64 {
    match value.as_str().unwrap() {
        "latest" | "finalized" => HEAD,
        text => u64::from_str_radix(&text[2..], 16).unwrap(),
    }
}

struct Log {
    address: u64,
    topics: Vec<String>,
    data: String,
    block: u64,
    transaction: u64,
    index: u64,
}

fn log<E: SolEvent>(address: u64, event: &E, block: u64, transaction: u64, index: u64) -> Log {
    let encoded = event.encode_log_data();
    Log {
        address,
        topics: encoded
            .topics()
            .iter()
            .map(|topic| format!("{topic:#x}"))
            .collect(),
        data: format!("0x{}", hex::encode(&encoded.data)),
        block,
        transaction,
        index,
    }
}

impl Log {
    /// Written by hand: a 200M gas block holds more than half a million of these.
    fn write(&self, out: &mut String) {
        write!(
            out,
            r#"{{"address":"{:#x}","topics":{},"data":"{}","blockHash":"{}","blockNumber":"0x{:x}","blockTimestamp":"0x{:x}","transactionHash":"{}","transactionIndex":"0x{:x}","logIndex":"0x{:x}","removed":false}}"#,
            evm(self.address),
            json!(self.topics),
            self.data,
            block_hash(self.block),
            self.block,
            timestamp(self.block),
            transaction_hash(self.block, self.transaction),
            self.transaction,
            self.index,
        )
        .unwrap();
    }
}

fn transaction_hash(block: u64, transaction: u64) -> String {
    format!(
        "0x{:064x}",
        (u128::from(block) << 64) + u128::from(transaction) + 1
    )
}

struct Chain {
    claims: u64,
    gas_limit: u64,
    logs: Vec<Log>,
    receipts: String,
    transactions: u64,
    claim_set: [u8; 32],
    calls: AtomicU64,
    traffic: Mutex<(u64, usize)>,
}

impl Chain {
    fn new(claims: u64, fake: u64, junk: u64, gas_limit: u64) -> Self {
        let mut logs = Vec::new();
        let mut events = Vec::new();
        for claim in 0..claims {
            let user = evm(CLAIMANT + claim);
            for (which, token) in SCORED.into_iter().enumerate() {
                logs.push(log(
                    token,
                    &IERC20::Transfer {
                        from: Evm::ZERO,
                        to: user,
                        value: U256::from(minted(claim)),
                    },
                    mint_block(claim),
                    which as u64,
                    which as u64 + claim * 2,
                ));
            }
            // The booster leaves and returns inside the window for every third wallet.
            if claim % 3 == 1 {
                for (step, from, to) in [(1, user, evm(ATTACKER)), (2, evm(ATTACKER), user)] {
                    logs.push(log(
                        BOOSTER,
                        &IERC1155::TransferSingle {
                            operator: user,
                            from,
                            to,
                            id: U256::from(1),
                            value: U256::from(1),
                        },
                        REFERENCE - 30_000 + step * 1_000,
                        claim,
                        claim,
                    ));
                }
            }
            logs.push(log(
                DEFI,
                &IDefiInsurance::ClaimRegistered {
                    claimId: U256::from(claim + 1),
                    incidentId: U256::from(7),
                    user,
                    insuredTokenAmount: 100 * WAD,
                    scoreToSpend: U256::from(WAD),
                    boosterAmount: U256::from(1),
                },
                OPEN + 10 + claim,
                0,
                0,
            ));
            events.push(ClaimEvent {
                kind: EventKind::Register,
                claim_id: BigUint::from(claim + 1),
                user: Address::from_str(&format!("{user:#x}")).unwrap(),
                amount: BigUint::from(100 * WAD),
                score_to_spend: BigUint::from(WAD),
                booster_amount: BigUint::from(1u8),
                block_number: OPEN + 10 + claim,
                log_index: 0,
            });
        }
        // About 2,700 gas per fake transfer and 400 per empty event; 16.7M gas per transaction.
        let mut index = 0;
        let mut transactions = 0;
        for (count, per_transaction, address) in [(fake, 6_000, SCORED[0]), (junk, 40_000, JUNK)] {
            for position in 0..count {
                let transaction = transactions + position / per_transaction;
                logs.push(if address == JUNK {
                    Log {
                        address,
                        topics: vec![],
                        data: "0x".to_owned(),
                        block: STUFFED,
                        transaction,
                        index,
                    }
                } else {
                    log(
                        address,
                        &IERC20::Transfer {
                            from: evm(ATTACKER),
                            to: evm(CLAIMANT),
                            value: U256::ZERO,
                        },
                        STUFFED,
                        transaction,
                        index,
                    )
                });
                index += 1;
            }
            transactions += count.div_ceil(per_transaction);
        }
        logs.sort_by_key(|log| (log.block, log.index));

        let mut receipts = String::from("[");
        for transaction in 0..transactions {
            if transaction > 0 {
                receipts.push(',');
            }
            write!(
                receipts,
                r#"{{"type":"0x2","status":"0x1","cumulativeGasUsed":"0xfeed00","logsBloom":"0x{}","transactionHash":"{}","transactionIndex":"0x{transaction:x}","blockHash":"{}","blockNumber":"0x{STUFFED:x}","gasUsed":"0xfeed00","logs":["#,
                "ff".repeat(256),
                transaction_hash(STUFFED, transaction),
                block_hash(STUFFED),
            )
            .unwrap();
            let mut first = true;
            for log in logs
                .iter()
                .filter(|log| log.block == STUFFED && log.transaction == transaction)
            {
                if !first {
                    receipts.push(',');
                }
                first = false;
                log.write(&mut receipts);
            }
            receipts.push_str("]}");
        }
        receipts.push(']');
        let claim_set = hex::decode(&claim_set_hash(&events).unwrap()[2..])
            .unwrap()
            .try_into()
            .unwrap();
        Self {
            claims,
            gas_limit,
            logs,
            receipts,
            transactions,
            claim_set,
            calls: AtomicU64::new(0),
            traffic: Mutex::new((0, 0)),
        }
    }

    fn answer(&self, method: &str, params: &Value) -> Result<String, (i64, String)> {
        Ok(match method {
            "eth_chainId" => json!("0x1").to_string(),
            "eth_getCode" => json!("0x01").to_string(),
            "eth_getBlockByNumber" => {
                let block = number(&params[0]);
                let transactions = if block == STUFFED {
                    (0..self.transactions)
                        .map(|index| transaction_hash(block, index))
                        .collect()
                } else {
                    vec![]
                };
                json!({
                    "number": format!("0x{block:x}"),
                    "timestamp": format!("0x{:x}", timestamp(block)),
                    "hash": block_hash(block),
                    "gasLimit": format!("0x{:x}", self.gas_limit),
                    "transactions": transactions,
                })
                .to_string()
            }
            "eth_getBlockReceipts" if number(&params[0]) == STUFFED => self.receipts.clone(),
            "eth_getBlockReceipts" => "[]".to_owned(),
            "eth_getLogs" => self.logs(&params[0])?,
            "eth_call" => {
                let input = hex::decode(&params[0]["data"].as_str().unwrap()[2..]).unwrap();
                let target = Evm::from_str(params[0]["to"].as_str().unwrap()).unwrap();
                let block = number(&params[1]);
                let output = if input.starts_with(&IMulticall3::aggregate3Call::SELECTOR) {
                    let calls = IMulticall3::aggregate3Call::abi_decode(&input)
                        .unwrap()
                        .calls;
                    let results = calls
                        .into_iter()
                        .map(|call| IMulticall3::Result {
                            success: true,
                            returnData: self.view(low(call.target), &call.callData, block).into(),
                        })
                        .collect::<Vec<_>>();
                    IMulticall3::aggregate3Call::abi_encode_returns(&results)
                } else {
                    self.view(low(target), &input, block)
                };
                json!(format!("0x{}", hex::encode(output))).to_string()
            }
            _ => return Err((-32_601, format!("the method {method} does not exist"))),
        })
    }

    fn logs(&self, filter: &Value) -> Result<String, (i64, String)> {
        let (from, to) = (number(&filter["fromBlock"]), number(&filter["toBlock"]));
        let address = low(Evm::from_str(filter["address"].as_str().unwrap()).unwrap());
        let wanted = filter["topics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|topic| match topic {
                Value::Null => None,
                Value::Array(options) => Some(options.clone()),
                single => Some(vec![single.clone()]),
            })
            .map(|options| {
                options.map(|options| {
                    options
                        .iter()
                        .map(|option| option.as_str().unwrap().to_ascii_lowercase())
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();
        let start = self.logs.partition_point(|log| log.block < from);
        let mut out = String::from("[");
        let mut count = 0;
        for log in self.logs[start..].iter().take_while(|log| log.block <= to) {
            if log.address != address
                || !wanted.iter().enumerate().all(|(index, options)| {
                    options.as_ref().is_none_or(|options| {
                        log.topics
                            .get(index)
                            .is_some_and(|topic| options.contains(topic))
                    })
                })
            {
                continue;
            }
            count += 1;
            if count > RESULT_LIMIT {
                return Err((
                    -32_602,
                    "query returns too many logs, narrow your filter: 20000".to_owned(),
                ));
            }
            if count > 1 {
                out.push(',');
            }
            log.write(&mut out);
        }
        out.push(']');
        Ok(out)
    }

    fn view(&self, to: u64, input: &[u8], block: u64) -> Vec<u8> {
        let selector: [u8; 4] = input[..4].try_into().unwrap();
        macro_rules! reply {
            ($call:ty, $value:expr) => {
                if selector == <$call>::SELECTOR {
                    return <$call>::abi_encode_returns(&$value);
                }
            };
        }
        if to == BOOSTER {
            // Every wallet held its booster long before the window.
            let call = IERC1155::balanceOfCall::abi_decode(input).unwrap();
            let claim = low(call.account) - CLAIMANT;
            let away = claim % 3 == 1 && (REFERENCE - 29_000..REFERENCE - 28_000).contains(&block);
            reply!(IERC1155::balanceOfCall, U256::from(u8::from(!away)));
        }
        if selector == IERC20::balanceOfCall::SELECTOR {
            let account = low(IERC20::balanceOfCall::abi_decode(input).unwrap().account);
            let claim = account - CLAIMANT;
            assert!(claim < self.claims);
            let balance = if to == INSURED {
                100 * WAD
            } else if block >= mint_block(claim) {
                minted(claim)
            } else {
                0
            };
            return IERC20::balanceOfCall::abi_encode_returns(&U256::from(balance));
        }
        reply!(
            IERC20::decimalsCall,
            if to == FEED || to == ORACLE { 8 } else { 18 }
        );
        reply!(ISingleAssetCoverPool::assetCall, evm(ASSET));
        reply!(
            ISingleAssetCoverPool::totalAssetsCall,
            U256::from(1_000_000 * WAD)
        );
        reply!(
            IAggregatorV3::latestRoundDataCall,
            IAggregatorV3::latestRoundDataReturn {
                roundId: U80::from(7),
                answer: I256::try_from(100_000_000i64).unwrap(),
                startedAt: U256::from(timestamp(block) - 60),
                updatedAt: U256::from(timestamp(block) - 60),
                answeredInRound: U80::from(7),
            }
        );
        reply!(IRegistry::defiInsuranceCall, evm(DEFI));
        reply!(IDefiInsurance::registryCall, evm(REGISTRY));
        reply!(
            IRegistry::boosterConfigCall,
            IRegistry::boosterConfigReturn {
                collection: evm(BOOSTER),
                tokenId: 1,
                boostBps: 100,
            }
        );
        reply!(
            IRegistry::coverPoolsCall,
            IRegistry::coverPoolsReturn {
                assets: vec![evm(ASSET)],
                poolAddrs: vec![evm(POOL)],
            }
        );
        reply!(IRegistry::maxOracleStalenessCall, 129_600);
        reply!(IRegistry::assetUsdFeedCall, evm(FEED));
        reply!(IRegistry::getScoredTokensCall, SCORED.map(evm).to_vec());
        reply!(
            IRegistry::getScoredRateHistoryCall,
            vec![IRegistry::RatePoint {
                fromBlock: SCORING_START,
                rate: WAD,
            }]
        );
        reply!(IRegistry::maxCoverPoolPayoutBpsCall, U256::from(5_000));
        reply!(IRegistry::scoreSpentCall, U256::ZERO);
        reply!(
            IRegistry::incidentOpenPriceConfigCall,
            IRegistry::IncidentOpenPriceConfig {
                twapBlocks: 7_200,
                sampleStepBlocks: 300,
                minimumDropBps: 2_000,
            }
        );
        reply!(IDefiInsurance::incidentPhaseWindowCall, 259_200);
        reply!(IDefiInsurance::incidentPoolsCall, vec![evm(POOL)]);
        reply!(
            IDefiInsurance::settlementParamsCall,
            IDefiInsurance::settlementParamsReturn {
                twapLookbackBlocks: 7_200,
                minHoldingRequired: HOLDING,
                sampleStepBlocks: 300,
            }
        );
        reply!(
            IDefiInsurance::getInsuredTokenCall,
            IDefiInsurance::InsuredToken {
                maxCoverageBps: 8_000,
                underlyingPriceOracle: evm(ORACLE),
                underlyingConversionAddress: Evm::ZERO,
                underlyingConversionCallData: Bytes::new(),
            }
        );
        reply!(
            IDefiInsurance::incidentsCall,
            IDefiInsurance::incidentsReturn {
                insuredToken: evm(INSURED),
                resolvedAt: 0,
                referenceBlock: REFERENCE,
                openBlock: OPEN,
                phaseDeadline: timestamp(DEADLINE),
                root: [0; 32].into(),
                unresolvedClaims: U256::from(self.claims),
                claimSetHash: self.claim_set.into(),
                teePcrHash: [0x44; 32].into(),
                protocolFeeShareBps: 2_000,
            }
        );
        panic!("unexpected call to {to:x}: 0x{}", hex::encode(selector));
    }
}

fn mint_block(claim: u64) -> u64 {
    SCORING_START + 1_000 + claim % 300_000
}

fn minted(claim: u64) -> u128 {
    (1 + u128::from(claim % 50)) * WAD
}

#[tokio::main]
async fn main() {
    let args = std::env::args()
        .skip(1)
        .map(|value| value.parse::<u64>().expect("numeric arguments"))
        .collect::<Vec<_>>();
    let argument = |index: usize, default| args.get(index).copied().unwrap_or(default);
    let (port, latency) = (argument(0, 8_545), argument(2, 0));
    let chain = Arc::new(Chain::new(
        argument(1, 1),
        argument(3, 0),
        argument(4, 0),
        argument(5, 60_000_000),
    ));
    let listener = TcpListener::bind(("127.0.0.1", port as u16)).await.unwrap();
    println!(
        "ready: {} claims, stuffed block receipts {} bytes",
        chain.claims,
        chain.receipts.len()
    );
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let chain = Arc::clone(&chain);
        tokio::spawn(async move {
            let mut bytes = Vec::new();
            let request: Value = loop {
                let mut buffer = [0u8; 16_384];
                let Ok(count @ 1..) = stream.read(&mut buffer).await else {
                    return;
                };
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n")
                    && let Ok(value) = serde_json::from_slice(&bytes[end + 4..])
                {
                    break value;
                }
            };
            tokio::time::sleep(Duration::from_millis(latency)).await;
            let batch = request.is_array();
            let members = if batch {
                request.as_array().unwrap().clone()
            } else {
                vec![request]
            };
            let mut body = String::from(if batch { "[" } else { "" });
            for (index, member) in members.iter().enumerate() {
                if index > 0 {
                    body.push(',');
                }
                chain.calls.fetch_add(1, Ordering::Relaxed);
                match chain.answer(member["method"].as_str().unwrap(), &member["params"]) {
                    Ok(result) => write!(
                        body,
                        r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                        member["id"]
                    ),
                    Err((code, message)) => write!(
                        body,
                        r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":{code},"message":"{message}"}}}}"#,
                        member["id"]
                    ),
                }
                .unwrap();
            }
            if batch {
                body.push(']');
            }
            {
                let mut traffic = chain.traffic.lock().unwrap();
                traffic.0 += body.len() as u64;
                if body.len() > traffic.1 {
                    traffic.1 = body.len();
                    println!(
                        "request {}: largest response so far {} bytes ({})",
                        chain.calls.load(Ordering::Relaxed),
                        body.len(),
                        members[0]["method"]
                    );
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(body.as_bytes()).await;
        });
    }
}

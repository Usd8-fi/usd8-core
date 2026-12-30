use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use usd8_settlement::rpc::{
    HttpRpc, LimitedRpc, LogFilter, LogMetrics, LogPart, Rpc, RpcError, RpcMetrics, get_logs,
    read_logs, validate_rpc_endpoint,
};

async fn mock_http(responses: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    tokio::spawn(async move {
        for response in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let count = stream.read(&mut buffer).await.unwrap();
                if count == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&bytes[..header_end + 4]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(str::to_owned)
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if bytes.len() >= header_end + 4 + length {
                        break;
                    }
                }
            }
            captured
                .lock()
                .unwrap()
                .push(String::from_utf8(bytes).unwrap());
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (format!("http://{address}"), requests)
}

fn response(status: &str, body: &str, extra_headers: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
        body.len()
    )
}

#[tokio::test]
async fn http_batch_orders_up_to_256_results_and_retries_the_whole_envelope() {
    for (count, retry) in [(169, false), (169, true), (256, false), (256, true)] {
        let results: Vec<_> = (1..=count)
            .rev()
            .map(|id| json!({"jsonrpc":"2.0","id":id,"result":format!("0x{id:x}")}))
            .collect();
        let mut responses = Vec::new();
        if retry {
            responses.push(response("503 Service Unavailable", "", ""));
        }
        responses.push(response("200 OK", &json!(results).to_string(), ""));
        let (url, requests) = mock_http(responses).await;
        let rpc = HttpRpc::new_with_retry_delay(&url, None, 1000, 1, 0).unwrap();
        let params: Vec<_> = (1..=count).map(|id| json!([{"to":"0x1111111111111111111111111111111111111111","data":"0x12345678"},format!("0x{id:x}")])).collect();
        let actual = rpc.batch_request("eth_call", params.clone()).await.unwrap();
        assert_eq!(
            actual,
            (1..=count)
                .map(|id| json!(format!("0x{id:x}")))
                .collect::<Vec<_>>()
        );
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), if retry { 2 } else { 1 });
        let bodies: Vec<Value> = captured
            .iter()
            .map(|r| serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap())
            .collect();
        for body in &bodies {
            assert_eq!(
                body.as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["params"].clone())
                    .collect::<Vec<_>>(),
                params
            );
        }
        if retry {
            assert_eq!(bodies[0], bodies[1]);
        }
        assert_eq!(rpc.metrics().logical_requests, count);
        assert_eq!(rpc.metrics().transport_attempts, captured.len() as u64);
        assert_eq!(rpc.metrics().transport_retries, u64::from(retry));
    }
}

#[tokio::test]
async fn http_batch_limits_and_response_failures_are_terminal() {
    let rpc = HttpRpc::new_with_retry_delay("http://127.0.0.1:1", None, 1000, 0, 0).unwrap();
    for params in [
        vec![],
        vec![json!([]); 257],
        vec![json!(["x".repeat(1024 * 1024)])],
    ] {
        assert!(matches!(
            rpc.batch_request("eth_call", params).await,
            Err(RpcError::InvalidBatch)
        ));
    }
    assert_eq!(rpc.metrics(), RpcMetrics::default());
    for wire in [
        response("200 OK", &" ".repeat(201), ""),
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            201,
            " ".repeat(201)
        ),
        response("200 OK", "not-json", ""),
        response("302 Found", "", "Location: http://127.0.0.1:9/secret\r\n"),
    ] {
        let (url, requests) = mock_http(vec![wire]).await;
        let rpc =
            HttpRpc::new_with_retry_delay_and_response_limit(&url, None, 1000, 2, 0, 200).unwrap();
        assert!(
            rpc.batch_request("eth_call", vec![json!([]); 2])
                .await
                .is_err()
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert_eq!(rpc.metrics().logical_requests, 2);
        assert_eq!(rpc.metrics().transport_attempts, 1);
    }
}

#[tokio::test]
async fn http_batch_timeout_retries_are_bounded_and_redacted() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/secret-key?token=secret-token",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move {
        let mut streams = Vec::new();
        for _ in 0..2 {
            streams.push(listener.accept().await.unwrap().0);
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        streams.len()
    });
    let rpc = HttpRpc::new_with_retry_delay(&endpoint, None, 30, 1, 0).unwrap();
    let error = rpc
        .batch_request("eth_call", vec![json!([]); 2])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("timed out"));
    assert!(!error.to_string().contains("secret"));
    assert_eq!(rpc.metrics().logical_requests, 2);
    assert_eq!(rpc.metrics().transport_attempts, 2);
    assert_eq!(rpc.metrics().transport_retries, 1);
    assert_eq!(server.await.unwrap(), 2);
}

#[tokio::test]
async fn conversion_batch_identity_is_rpc_free_and_unsupported_is_explicit() {
    struct NoBatch;
    #[async_trait]
    impl Rpc for NoBatch {
        async fn request(&self, _: &str, _: Value) -> Result<Value, RpcError> {
            panic!("serial fallback");
        }
        fn metrics(&self) -> RpcMetrics {
            RpcMetrics::default()
        }
    }
    use usd8_settlement::{Address, chain::ratios_at};
    let blocks = [1, 2, 3];
    let ratios = ratios_at(&NoBatch, Address::from_bytes([0; 20]), &[], &blocks)
        .await
        .unwrap();
    assert_eq!(ratios.len(), 3);
    assert!(
        ratios
            .iter()
            .all(|r| r.to_string() == "1000000000000000000")
    );
    assert!(
        ratios_at(&NoBatch, Address::from_bytes([1; 20]), &[], &blocks)
            .await
            .unwrap_err()
            .to_string()
            .contains("does not support")
    );
    assert!(
        ratios_at(
            &NoBatch,
            Address::from_bytes([1; 20]),
            &vec![0; 16 * 1024 + 1],
            &blocks
        )
        .await
        .is_err()
    );
}

#[test]
fn drpc_key_is_restricted_to_exact_trusted_https_endpoint() {
    assert!(validate_rpc_endpoint("https://lb.drpc.org/ogrpc?network=ethereum", true).is_ok());
    for endpoint in [
        "https://arbitrary.example",
        "http://lb.drpc.org/ogrpc?network=ethereum",
        "https://lb.drpc.org:8443/ogrpc?network=ethereum",
        "https://user@lb.drpc.org/ogrpc?network=ethereum",
        "https://lb.drpc.org.evil.example/",
    ] {
        assert!(
            validate_rpc_endpoint(endpoint, true)
                .unwrap_err()
                .to_string()
                .contains("refusing to send DRPC_KEY"),
            "accepted {endpoint}"
        );
    }

    assert!(
        HttpRpc::new("http://127.0.0.1:1", None, 120_001)
            .err()
            .unwrap()
            .to_string()
            .contains("120000")
    );
    assert!(
        HttpRpc::new_with_retry_delay("http://127.0.0.1:1", None, 1_000, 9, 1)
            .err()
            .unwrap()
            .to_string()
            .contains("retry policy")
    );
    assert!(
        HttpRpc::new_with_https_proxy(
            "https://lb.drpc.org/ogrpc?network=ethereum",
            Some("test-key"),
            1_000,
            "http://127.0.0.1:8080",
        )
        .is_ok()
    );
    assert!(
        HttpRpc::new_with_https_proxy(
            "https://lb.drpc.org/ogrpc?network=ethereum",
            Some("test-key"),
            1_000,
            "not a proxy URL",
        )
        .is_err()
    );
}

#[tokio::test]
async fn http_transport_retries_without_counting_extra_logical_requests() {
    let ok = r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
    let (url, requests) = mock_http(vec![
        response("500 Internal Server Error", "temporary", ""),
        response("200 OK", ok, ""),
    ])
    .await;
    let rpc = HttpRpc::new_with_retry_delay(&url, None, 1_000, 5, 1).unwrap();

    assert_eq!(rpc.request("eth_chainId", json!([])).await.unwrap(), "0x1");
    assert_eq!(
        rpc.metrics(),
        RpcMetrics {
            logical_requests: 1,
            transport_attempts: 2,
            transport_responses: 2,
            transport_retries: 1,
        }
    );
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert!(
        captured
            .iter()
            .all(|request| request.contains("eth_chainId"))
    );
}

#[tokio::test]
async fn redirects_and_malformed_json_rpc_responses_fail_closed() {
    let (redirect_url, _) = mock_http(vec![response(
        "302 Found",
        "",
        "Location: http://127.0.0.1:9/stolen\r\n",
    )])
    .await;
    let redirect = HttpRpc::new_with_retry_delay(&redirect_url, None, 1_000, 0, 1).unwrap();
    assert!(redirect.request("eth_chainId", json!([])).await.is_err());

    let wrong_id = r#"{"jsonrpc":"2.0","id":99,"result":"0x1"}"#;
    let (bad_url, _) = mock_http(vec![response("200 OK", wrong_id, "")]).await;
    let bad = HttpRpc::new_with_retry_delay(&bad_url, None, 1_000, 0, 1).unwrap();
    assert!(
        bad.request("eth_chainId", json!([]))
            .await
            .unwrap_err()
            .to_string()
            .contains("response id")
    );
}

#[tokio::test]
async fn response_body_is_capped_and_truncated_body_is_retried() {
    let ok = r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
    let (oversized_url, _) = mock_http(vec![response("200 OK", ok, "")]).await;
    let oversized =
        HttpRpc::new_with_retry_delay_and_response_limit(&oversized_url, None, 1_000, 0, 1, 32)
            .unwrap();
    assert!(
        oversized
            .request("eth_chainId", json!([]))
            .await
            .unwrap_err()
            .to_string()
            .contains("response exceeds")
    );

    let chunked = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        ok.len(),
        ok
    );
    let (chunked_url, _) = mock_http(vec![chunked]).await;
    let chunked =
        HttpRpc::new_with_retry_delay_and_response_limit(&chunked_url, None, 1_000, 0, 1, 32)
            .unwrap();
    assert!(
        chunked
            .request("eth_chainId", json!([]))
            .await
            .unwrap_err()
            .to_string()
            .contains("response exceeds")
    );

    let truncated = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        ok.len() + 10,
        &ok[..ok.len() / 2]
    );
    let (retry_url, requests) = mock_http(vec![truncated, response("200 OK", ok, "")]).await;
    let retry =
        HttpRpc::new_with_retry_delay_and_response_limit(&retry_url, None, 1_000, 1, 1, 1_024)
            .unwrap();
    assert_eq!(
        retry.request("eth_chainId", json!([])).await.unwrap(),
        "0x1"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert_eq!(retry.metrics().transport_retries, 1);
}

#[derive(Clone)]
struct StaticLogs {
    logs: Arc<Vec<Value>>,
}

#[async_trait]
impl Rpc for StaticLogs {
    async fn request(&self, method: &str, _params: Value) -> Result<Value, RpcError> {
        assert_eq!(method, "eth_getLogs");
        Ok(Value::Array(self.logs.as_ref().clone()))
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

async fn rejected_static_logs(logs: Vec<Value>, filter: LogFilter) -> String {
    get_logs(
        &StaticLogs {
            logs: Arc::new(logs),
        },
        &filter,
        1,
        2,
        1_000,
    )
    .await
    .unwrap_err()
    .to_string()
}

fn log(block: u64, index: u64) -> Value {
    json!({
        "address": "0x0000000000000000000000000000000000000001",
        "topics": [format!("0x{}", "11".repeat(32))],
        "data": "0x",
        "blockNumber": format!("0x{block:x}"),
        "blockHash": format!("0x{}", "aa".repeat(32)),
        "transactionHash": format!("0x{index:064x}"),
        "logIndex": format!("0x{index:x}"),
        "removed": false
    })
}

fn filter() -> LogFilter {
    LogFilter {
        address: "0x0000000000000000000000000000000000000001".to_owned(),
        topics: vec![],
    }
}

#[tokio::test]
async fn returned_logs_are_bound_to_requested_range_filter_and_position() {
    let outside = rejected_static_logs(vec![log(3, 0)], filter()).await;
    assert!(outside.contains("outside requested range"));

    let mut wrong_address = log(1, 0);
    wrong_address["address"] = json!("0x0000000000000000000000000000000000000002");
    let address = rejected_static_logs(vec![wrong_address], filter()).await;
    assert!(address.contains("does not match requested address"));

    let mut wrong_topic = log(1, 0);
    wrong_topic["topics"][0] = json!(format!("0x{}", "22".repeat(32)));
    let topic_filter = LogFilter {
        address: "0x0000000000000000000000000000000000000001".to_owned(),
        topics: vec![json!(format!("0x{}", "11".repeat(32)))],
    };
    let topic = rejected_static_logs(vec![wrong_topic], topic_filter).await;
    assert!(topic.contains("does not match requested topics"));

    let mut missing_removed = log(1, 0);
    missing_removed.as_object_mut().unwrap().remove("removed");
    let removed = rejected_static_logs(vec![missing_removed], filter()).await;
    assert!(removed.contains("missing removed"));

    let mut too_many_topics = log(1, 0);
    too_many_topics["topics"] = Value::Array(
        (0..5)
            .map(|index| json!(format!("0x{index:064x}")))
            .collect(),
    );
    let topics = rejected_static_logs(vec![too_many_topics], filter()).await;
    assert!(topics.contains("more than four topics"));

    let first = log(1, 0);
    let mut conflicting = log(1, 1);
    conflicting["logIndex"] = json!("0x0");
    let duplicate = rejected_static_logs(vec![first, conflicting], filter()).await;
    assert!(duplicate.contains("duplicate log position"));
}

fn block_number(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

fn json_error(code: i64, message: &str) -> RpcError {
    RpcError::JsonRpc {
        code,
        message: message.to_owned(),
    }
}

type LogAnswer = dyn Fn(u64, u64) -> Option<RpcError> + Send + Sync;

/// Serves `logs`, unless `refuse` returns an error for the requested range. `alive` is whether
/// it still answers a trivial request.
#[derive(Clone)]
struct Provider {
    logs: Arc<Vec<Value>>,
    refuse: Arc<LogAnswer>,
    calls: Arc<Mutex<Vec<(u64, u64)>>>,
    alive: bool,
}

fn provider(
    logs: Vec<Value>,
    refuse: impl Fn(u64, u64) -> Option<RpcError> + Send + Sync + 'static,
) -> Provider {
    Provider {
        logs: Arc::new(logs),
        refuse: Arc::new(refuse),
        calls: Arc::default(),
        alive: true,
    }
}

#[async_trait]
impl Rpc for Provider {
    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "eth_getLogs" => {
                let from = block_number(&params[0]["fromBlock"]);
                let to = block_number(&params[0]["toBlock"]);
                self.calls.lock().unwrap().push((from, to));
                if let Some(error) = (self.refuse)(from, to) {
                    return Err(error);
                }
                Ok(self
                    .logs
                    .iter()
                    .filter(|log| (from..=to).contains(&block_number(&log["blockNumber"])))
                    .cloned()
                    .collect())
            }
            "eth_blockNumber" if self.alive => Ok(json!("0x1")),
            "eth_blockNumber" => Err(RpcError::Transport {
                method: method.to_owned(),
                message: "timed out".to_owned(),
            }),
            _ => unreachable!("{method}"),
        }
    }

    fn metrics(&self) -> RpcMetrics {
        RpcMetrics::default()
    }
}

/// The blocks of all logs, and the blocks whose logs could not be read.
async fn read_down_to(
    min_range: u64,
    rpc: &Provider,
    from: u64,
    to: u64,
) -> Result<(Vec<u64>, Vec<u64>, LogMetrics), RpcError> {
    let (mut logs, mut unread) = (Vec::new(), Vec::new());
    let metrics = read_logs(rpc, &filter(), from, to, 100_000, min_range, |part| {
        match part {
            LogPart::Logs(part) => logs.extend(blocks(&part)),
            LogPart::Unread(from, to, _) => unread.extend(from..=to),
        }
        Ok::<_, RpcError>(())
    })
    .await?;
    logs.sort_unstable();
    unread.sort_unstable();
    Ok((logs, unread, metrics))
}

async fn read(
    rpc: &Provider,
    from: u64,
    to: u64,
) -> Result<(Vec<u64>, Vec<u64>, LogMetrics), RpcError> {
    read_down_to(1, rpc, from, to).await
}

fn blocks(logs: &[usd8_settlement::rpc::RpcLog]) -> Vec<u64> {
    logs.iter().map(|entry| entry.block_number).collect()
}

const SPAN_FROM: u64 = 26_211_065;
const SPAN_TO: u64 = 26_624_255; // 413,191 blocks: the mainnet USD8 scoring history.

fn sparse_history() -> (Vec<Value>, Vec<u64>) {
    let expected = (0..40u64)
        .map(|index| SPAN_FROM + index * 10_007)
        .collect::<Vec<_>>();
    let logs = expected
        .iter()
        .enumerate()
        .map(|(index, block)| log(*block, index as u64))
        .collect();
    (logs, expected)
}

#[tokio::test]
async fn log_range_policy_and_empty_spans() {
    let rpc = provider(vec![], |_, _| None);
    assert!(matches!(
        get_logs(&rpc, &filter(), 1, 2, 0).await,
        Err(RpcError::InvalidLogPolicy)
    ));
    let (logs, metrics) = get_logs(&rpc, &filter(), 9, 8, 100_000).await.unwrap();
    assert!(logs.is_empty());
    assert_eq!(metrics.requests, 0);
    assert!(rpc.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn whole_scoring_history_needs_one_request_per_100k_blocks() {
    let (source, expected) = sparse_history();
    let rpc = provider(source, |_, _| None);
    let (logs, metrics) = get_logs(&rpc, &filter(), SPAN_FROM, SPAN_TO, 100_000)
        .await
        .unwrap();
    assert_eq!(blocks(&logs), expected);
    assert_eq!(metrics.requests, 5);
    let mut calls = rpc.calls.lock().unwrap().clone();
    calls.sort_unstable();
    assert_eq!(calls[0], (SPAN_FROM, SPAN_FROM + 99_999));
    assert_eq!(calls[4], (SPAN_FROM + 400_000, SPAN_TO));
    assert!(calls.windows(2).all(|pair| pair[0].1 + 1 == pair[1].0));
}

/// More than 1,000 results used to be treated as truncated.
#[tokio::test]
async fn more_than_a_thousand_results_are_accepted() {
    let source = (0..5_000).map(|index| log(500, index)).collect::<Vec<_>>();
    let rpc = provider(source, |_, _| None);
    let (logs, metrics) = get_logs(&rpc, &filter(), 1, 100_000, 100_000)
        .await
        .unwrap();
    assert_eq!(logs.len(), 5_000);
    assert_eq!(metrics.requests, 1);
}

#[tokio::test]
async fn every_refusal_wording_narrows_to_the_stuffed_block() {
    const STUFFED: u64 = 26_250_000;
    let refusals: Vec<fn() -> RpcError> = vec![
        || {
            json_error(
                -32_602,
                "query returns too many logs, narrow your filter: 20000",
            )
        },
        || json_error(-32_005, "query returned more than 10000 results"),
        || json_error(-32_000, "Log response size exceeded"),
        || {
            json_error(
                -32_602,
                "Log response size exceeded. Try with this block range should work: [0x1, 0x2]",
            )
        },
        || json_error(-32_000, "some wording nobody has seen before"),
        || RpcError::ResponseTooLarge {
            method: "eth_getLogs".to_owned(),
            limit: 1,
        },
        || RpcError::HttpStatus {
            method: "eth_getLogs".to_owned(),
            status: 413,
        },
        || RpcError::HttpStatus {
            method: "eth_getLogs".to_owned(),
            status: 400,
        },
    ];
    for refusal in refusals {
        let (source, expected) = sparse_history();
        let rpc = provider(source, move |from, to| {
            (from..=to).contains(&STUFFED).then(refusal)
        });
        let (logs, unread, metrics) = read(&rpc, SPAN_FROM, SPAN_TO).await.unwrap();
        assert_eq!(logs, expected);
        assert_eq!(unread, [STUFFED]);
        // One window down to one block in five steps. Only the failing part is split again.
        assert_eq!((metrics.splits, metrics.requests), (5, 5 + 5 * 10));
        // Claims have no such fallback, so an incomplete list is an error.
        assert_eq!(
            get_logs(&rpc, &filter(), SPAN_FROM, SPAN_TO, 100_000)
                .await
                .unwrap_err()
                .to_string(),
            refusal().to_string()
        );
    }
}

/// The old limit was 512 blocks: one more, for about 14 ETH, stopped every settlement.
#[tokio::test]
async fn any_number_of_stuffed_blocks_is_isolated() {
    for stuffed in [
        (0..5_000).map(|index| 1 + index * 19).collect::<Vec<u64>>(),
        (20_000..50_000).collect(),
    ] {
        let refused = stuffed.clone();
        let rpc = provider(vec![log(99_999, 1)], move |from, to| {
            let next = refused.partition_point(|block| *block < from);
            refused
                .get(next)
                .is_some_and(|block| *block <= to)
                .then(|| json_error(-32_602, "query returns too many logs"))
        });
        let (logs, unread, metrics) = read(&rpc, 1, 100_000).await.unwrap();
        assert_eq!(logs, [99_999]);
        assert_eq!(unread, stuffed);
        assert!(metrics.requests < 13 * stuffed.len() as u64);
    }

    // Stopping at 1,000 blocks: the whole window costs at most 111 requests, however many
    // blocks are stuffed, and every stuffed block is inside a range handed over as unread.
    let stuffed = (0..100_000).step_by(97).collect::<BTreeSet<u64>>();
    let refused = stuffed.clone();
    let rpc = provider(vec![log(99_999, 1)], move |from, to| {
        let error = || json_error(-32_602, "query returns too many logs");
        refused.range(from..=to).next().map(|_| error())
    });
    let (logs, unread, metrics) = read_down_to(1_000, &rpc, 0, 99_999).await.unwrap();
    assert!(logs.is_empty() && unread.into_iter().eq(0..100_000));
    assert_eq!(metrics.requests, 1 + 10 + 100);

    // Even a provider that serves no logs at all costs little more than a request per block.
    let rpc = provider(vec![], |_, _| Some(json_error(-32_000, "no")));
    let (_, unread, metrics) = read(&rpc, 1, 5_000).await.unwrap();
    assert_eq!(unread.len(), 5_000);
    assert_eq!(metrics.requests, 1 + 10 + 100 + 1_000 + 5_000);
}

#[tokio::test]
async fn a_provider_width_limit_is_learned_instead_of_rediscovered() {
    let (source, expected) = sparse_history();
    let rpc = provider(source, |from, to| {
        (to - from + 1 > 10_000)
            .then(|| json_error(-32_600, "eth_getLogs is limited to a 10,000 range"))
    });
    let (logs, metrics) = get_logs(&rpc, &filter(), SPAN_FROM, SPAN_TO, 100_000)
        .await
        .unwrap();
    assert_eq!(blocks(&logs), expected);
    // One refusal for each of the five ranges already asked for, then 10,000 blocks at a time.
    assert_eq!((metrics.errors, metrics.requests), (5, 5 + 42));
}

/// Even if a stuffed block is refused with words that look like a width limit.
#[tokio::test]
async fn a_misread_refusal_never_reduces_the_history_to_single_block_requests() {
    let rpc = provider(vec![log(50_000, 1)], |from, to| {
        (from..=to)
            .contains(&50_000)
            .then(|| json_error(-32_000, "block range refused"))
    });
    let (_, unread, metrics) = read(&rpc, 1, 100_000).await.unwrap();
    assert_eq!(unread, [50_000]);
    assert!(metrics.requests < 450, "{}", metrics.requests);
}

#[tokio::test]
async fn an_outage_stops_the_read_but_a_block_the_provider_gives_up_on_does_not() {
    let outages: Vec<fn() -> RpcError> = vec![
        || RpcError::Transport {
            method: "eth_getLogs".to_owned(),
            message: "timed out".to_owned(),
        },
        || RpcError::HttpStatus {
            method: "eth_getLogs".to_owned(),
            status: 503,
        },
        || RpcError::HttpStatus {
            method: "eth_getLogs".to_owned(),
            status: 429,
        },
        || json_error(-32_000, "rate limit exceeded"),
        || json_error(-32_000, "request timed out"),
    ];
    for outage in outages {
        // Nothing answers any more: stop at once instead of asking for ever smaller ranges.
        let mut down = provider(vec![], move |_, _| Some(outage()));
        down.alive = false;
        let error = read(&down, 1, 80_000).await.unwrap_err();
        assert_eq!(error.to_string(), outage().to_string());
        assert_eq!(down.calls.lock().unwrap().as_slice(), [(1, 80_000)]);

        // A range that is merely too slow succeeds once it is narrower.
        let slow = provider(vec![log(70_000, 1)], move |from, to| {
            (to - from + 1 > 2_000).then(outage)
        });
        let (logs, unread, _) = read(&slow, 1, 80_000).await.unwrap();
        assert_eq!((logs, unread), (vec![70_000], vec![]));

        // One block so full that the provider gives up on it every time.
        let stuffed = provider(vec![log(70_000, 1)], move |from, to| {
            (from..=to).contains(&30_000).then(outage)
        });
        let (logs, unread, _) = read(&stuffed, 1, 80_000).await.unwrap();
        assert_eq!((logs, unread), (vec![70_000], vec![30_000]));
    }
}

/// The public score API must not let one request spend the provider's credit.
#[tokio::test]
async fn a_calculation_stops_at_its_request_limit() {
    let rpc = provider(vec![], |_, _| Some(json_error(-32_000, "no")));
    let limited = LimitedRpc::new(&rpc, 300);
    let error = read_logs(&limited, &filter(), 1, 100_000, 100_000, 1, |_| {
        Ok::<_, RpcError>(())
    })
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RpcError::LogBudgetExceeded("calculation requests")
    ));
    assert_eq!(rpc.calls.lock().unwrap().len(), 300);
}

#[tokio::test]
async fn failures_a_smaller_range_cannot_fix_stop_at_once() {
    let fatal: Vec<fn() -> RpcError> = vec![
        || RpcError::HttpStatus {
            method: "eth_getLogs".to_owned(),
            status: 401,
        },
        || RpcError::HttpStatus {
            method: "eth_getLogs".to_owned(),
            status: 403,
        },
        || json_error(-32_601, "the method eth_getLogs does not exist"),
        || RpcError::InvalidResponse {
            method: "eth_getLogs".to_owned(),
            message: "body is not valid JSON".to_owned(),
        },
        || RpcError::LogBudgetExceeded("verification requests"),
    ];
    for error in fatal {
        let rpc = provider(vec![], move |_, _| Some(error()));
        assert!(get_logs(&rpc, &filter(), 1, 80_000, 100_000).await.is_err());
        assert_eq!(rpc.calls.lock().unwrap().len(), 1);
    }
}

/// HTTP server that answers each request with `answer(method, params)` as (status, body),
/// and records how many requests were open at the same time.
async fn http_provider(
    delay_ms: u64,
    answer: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
) -> (String, Arc<Mutex<[usize; 2]>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // [open, peak]
    let load = Arc::new(Mutex::new([0usize; 2]));
    let seen = Arc::clone(&load);
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (seen, answer) = (Arc::clone(&seen), Arc::clone(&answer));
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let request: Value = loop {
                    let mut buffer = [0u8; 4096];
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n")
                        && let Ok(value) = serde_json::from_slice(&bytes[end + 4..])
                    {
                        break value;
                    }
                };
                let method = request["method"].as_str().unwrap();
                {
                    let mut load = seen.lock().unwrap();
                    load[0] += 1;
                    load[1] = load[1].max(load[0]);
                }
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                let (status, mut body) = answer(method, &request["params"]);
                body["jsonrpc"] = json!("2.0");
                body["id"] = request["id"].clone();
                let body = body.to_string();
                seen.lock().unwrap()[0] -= 1;
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body.as_bytes()).await;
            });
        }
    });
    (url, load)
}

#[tokio::test]
async fn http_400_refusals_keep_their_json_rpc_error_and_are_not_retried() {
    let (url, _) = http_provider(0, |_, params| {
        let width = block_number(&params[0]["toBlock"]) - block_number(&params[0]["fromBlock"]) + 1;
        if width > 10_000 {
            let error = json!({"code": -32600, "message": "limited to a 10,000 range"});
            (400, json!({ "error": error }))
        } else {
            (200, json!({ "result": [] }))
        }
    })
    .await;
    let rpc = HttpRpc::new_with_retry_delay(&url, None, 5_000, 5, 1).unwrap();
    let error = rpc
        .request(
            "eth_getLogs",
            json!([{"fromBlock": "0x1", "toBlock": "0xffff"}]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, RpcError::JsonRpc { code: -32_600, .. }));
    assert_eq!(rpc.metrics().transport_retries, 0);
    get_logs(&rpc, &filter(), 1, 40_000, 100_000).await.unwrap();
    assert_eq!(rpc.metrics().transport_retries, 0);
}

/// Tenderly's public gateway names its 1,500-block limit only in `data`.
#[tokio::test]
async fn a_range_limit_explained_only_in_error_data_is_learned() {
    let (url, _) = http_provider(0, |_, params| {
        let width = block_number(&params[0]["toBlock"]) - block_number(&params[0]["fromBlock"]) + 1;
        if width > 1_500 {
            let data = "Block range too large: maximum 1500 blocks without an access key";
            let error = json!({"code": -32602, "message": "invalid params", "data": data});
            (200, json!({ "error": error }))
        } else {
            (200, json!({ "result": [] }))
        }
    })
    .await;
    let rpc = HttpRpc::new_with_retry_delay(&url, None, 5_000, 5, 1).unwrap();
    let (_, metrics) = get_logs(&rpc, &filter(), 1, 7_200, 10_000_000)
        .await
        .unwrap();
    // 7,200 blocks in one request, then 1,000 at a time.
    assert_eq!((metrics.errors, metrics.requests), (1, 9));
}

#[tokio::test]
async fn rate_limits_sent_as_http_200_are_retried() {
    let remaining = Mutex::new(3);
    let (url, _) = http_provider(0, move |_, _| {
        let mut remaining = remaining.lock().unwrap();
        if *remaining > 0 {
            *remaining -= 1;
            return (
                200,
                json!({"error": {"code": 15, "message": "Too many requests"}}),
            );
        }
        (200, json!({ "result": "0x1" }))
    })
    .await;
    let rpc = HttpRpc::new_with_retry_delay(&url, None, 5_000, 5, 1).unwrap();
    assert_eq!(rpc.request("eth_chainId", json!([])).await.unwrap(), "0x1");
    assert_eq!(rpc.metrics().transport_retries, 3);
}

/// One slow provider node must not hold up a whole settlement or score.
#[tokio::test]
async fn a_hanging_attempt_is_abandoned_after_three_seconds_and_repeated() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let hanging = listener.accept().await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer).await.unwrap();
        let ok = r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
        stream
            .write_all(response("200 OK", ok, "").as_bytes())
            .await
            .unwrap();
        drop(hanging);
    });
    let rpc = HttpRpc::new_with_retry_delay(&url, None, 60_000, 1, 1).unwrap();
    let started = std::time::Instant::now();
    assert_eq!(rpc.request("eth_chainId", json!([])).await.unwrap(), "0x1");
    let elapsed = started.elapsed().as_secs_f64();
    assert!((3.0..5.0).contains(&elapsed), "{elapsed}");
    assert_eq!(rpc.metrics().transport_retries, 1);
}

#[tokio::test]
async fn at_most_sixteen_requests_run_at_once() {
    let (url, load) = http_provider(20, |_, _| (200, json!({ "result": [] }))).await;
    let rpc = HttpRpc::new_with_retry_delay(&url, None, 5_000, 0, 1).unwrap();
    get_logs(&rpc, &filter(), 1, 80, 1).await.unwrap();
    let peak = load.lock().unwrap()[1];
    assert!(peak > 1 && peak <= 16, "{peak} requests at once");
}

/// dRPC delivers compressed logs about six times faster. The byte limit applies to the
/// decompressed size, so a small compressed body cannot expand without bound.
#[tokio::test]
async fn compressed_responses_are_read_and_still_limited_by_their_real_size() {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    for (padding, accepted) in [(100usize, true), (64 * 1024 * 1024, false)] {
        let body = json!({"jsonrpc": "2.0", "id": 1, "result": "0".repeat(padding)}).to_string();
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(body.as_bytes()).unwrap();
        let packed = encoder.finish().unwrap();
        assert!(packed.len() < 100_000);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let count = stream.read(&mut buffer).await.unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                packed.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&packed).await;
            String::from_utf8_lossy(&buffer[..count]).to_ascii_lowercase()
        });
        let rpc = HttpRpc::new_with_retry_delay(&url, None, 5_000, 0, 1).unwrap();
        let result = rpc.request("eth_chainId", json!([])).await;
        assert!(server.await.unwrap().contains("accept-encoding: gzip"));
        if accepted {
            assert_eq!(result.unwrap().as_str().unwrap().len(), padding);
        } else {
            assert!(matches!(result, Err(RpcError::ResponseTooLarge { .. })));
        }
    }
}

#![cfg(feature = "parent")]

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use usd8_tee_job_api::{TerminalEnvelope, UPLOAD_TOKEN_HEADER, store_result};

/// Serves the job API and the storage on one port. Every request for a link gets a new one;
/// uploads are answered with `uploads` in turn. Returns the address and the requests seen.
async fn server(uploads: &'static [u16]) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (requests, origin) = (seen.clone(), address.clone());
    tokio::spawn(async move {
        let mut uploads = uploads.iter();
        for link in 0.. {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            let mut chunk = [0u8; 4096];
            // A link request ends with its headers, an upload with its JSON.
            loop {
                let end = if request.starts_with("GET") {
                    "\r\n\r\n"
                } else {
                    "}}"
                };
                if request.ends_with(end) {
                    break;
                }
                let read = stream.read(&mut chunk).await.unwrap();
                request.push_str(std::str::from_utf8(&chunk[..read]).unwrap());
            }
            let (status, body) = if request.starts_with("GET") {
                (
                    200,
                    format!(r#"{{"uploadUrl":"{origin}/terminal/{link}"}}"#),
                )
            } else {
                (*uploads.next().unwrap(), String::new())
            };
            requests.lock().unwrap().push(request);
            let answer = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (address, seen)
}

async fn store(uploads: &'static [u16]) -> (bool, Vec<String>) {
    let (address, seen) = server(uploads).await;
    let stored = store_result(
        &reqwest::Client::new(),
        &format!("{address}/jobs/a"),
        "secret",
        &TerminalEnvelope::failed(&"a".repeat(64), "PARENT_FAILED"),
        &[Duration::ZERO; 2],
    )
    .await;
    let requests = seen.lock().unwrap().clone();
    (stored.is_ok(), requests)
}

#[tokio::test]
async fn result_goes_to_a_fresh_link_and_never_replaces_another() {
    let (stored, requests) = store(&[200]).await;
    assert!(stored);
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains(&format!("{UPLOAD_TOKEN_HEADER}: secret")));
    assert!(requests[1].starts_with("PUT /terminal/0 "));
    assert!(requests[1].contains("if-none-match: *"));
    assert!(requests[1].contains("content-type: application/json"));
    // The storage must not learn the token.
    assert!(!requests[1].contains("secret"));
}

#[tokio::test]
async fn every_attempt_uses_a_new_link() {
    // An expired link, an outage, then success.
    let (stored, requests) = store(&[403, 503, 200]).await;
    assert!(stored);
    assert_eq!(requests.len(), 6);
    assert!(requests[5].starts_with("PUT /terminal/4 "));
    // The first answer was lost, but the result is there.
    assert!(store(&[503, 412]).await.0);
    let (stored, requests) = store(&[403, 403, 403]).await;
    assert!(!stored);
    assert_eq!(requests.len(), 6);
}

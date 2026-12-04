use std::sync::atomic::{AtomicUsize, Ordering};

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde_json::{Value, json};

use super::{block_on, sign_test_index};
use crate::catalog::read_official_index;
use crate::host::{Host, HostError, HostFuture, encode};
use crate::manifest::OFFICIAL_REPO_URL;

const SIGNED_INDEX: &str = include_str!("../../worker/repo-index.json");

struct HttpOnly {
    response: HttpResponse,
    calls: AtomicUsize,
}

impl Host for HttpOnly {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        assert_eq!((service, method), (services::HTTP, "request"));
        assert_eq!(self.calls.fetch_add(1, Ordering::Relaxed), 0);
        let request: HttpRequest = serde_json::from_value(input).unwrap();
        assert_eq!(request.url, format!("{OFFICIAL_REPO_URL}/index.json"));
        assert_eq!(request.method, "GET");
        assert_eq!(request.headers["accept"], "application/json");
        assert!(!request.headers.contains_key("authorization"));
        assert!(request.body.is_none());
        Box::pin(async { encode(&self.response) })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        panic!("unexpected event: {topic}");
    }
}

fn read(status: u16, body: String) -> Result<Value, HostError> {
    let headers = [(
        "www-authenticate".to_owned(),
        "Bearer resource_metadata=\"https://example.invalid/metadata\"".to_owned(),
    )]
    .into_iter()
    .collect();
    let host = HttpOnly {
        response: HttpResponse {
            status,
            headers,
            body,
        },
        calls: AtomicUsize::new(0),
    };
    let result = block_on(read_official_index(&host));
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
    result
}

#[test]
fn returns_verified_entries_but_not_unknown_fields() {
    let mut body: Value = serde_json::from_str(SIGNED_INDEX).unwrap();
    body["unverified"] = json!({"arbitrary": "content"});
    let result = read(200, body.to_string()).unwrap();
    assert_eq!(result["plugins"], body["plugins"]);
    assert!(!result["plugins"].as_array().unwrap().is_empty());
    assert!(result.get("unverified").is_none());
}

#[test]
fn rejects_changed_content_and_a_different_signing_key() {
    let mut body: Value = serde_json::from_str(SIGNED_INDEX).unwrap();
    body["generated_at"] = json!("tampered");
    assert_eq!(
        read(200, body.to_string()).unwrap_err().code,
        "bad_signature"
    );
    let (other_index, _) = sign_test_index([7; 32], OFFICIAL_REPO_URL, vec![]);
    assert_eq!(read(200, other_index).unwrap_err().code, "key_mismatch");
}

#[test]
fn does_not_discover_authentication_on_an_http_challenge() {
    assert_eq!(read(401, String::new()).unwrap_err().code, "http_status");
}

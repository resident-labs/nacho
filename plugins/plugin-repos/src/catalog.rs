use std::collections::BTreeMap;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;

use crate::crypto;
use crate::host::{Host, HostError, call_json};
use crate::model::SignedRepoIndex;

const USER_AGENT: &str = "nacho-plugin-repos/0.1.0";

pub(crate) fn index_url(repo_url: &str) -> String {
    format!("{}/index.json", repo_url.trim_end_matches('/'))
}

#[cfg(any(feature = "native", test))]
pub(crate) async fn read_official_index<H: Host>(host: &H) -> Result<serde_json::Value, HostError> {
    use crate::manifest::{OFFICIAL_PUBLIC_KEY, OFFICIAL_REPO_URL};

    let url = index_url(OFFICIAL_REPO_URL);
    let response = send_get(host, &url, Some("application/json"), None).await?;
    let (index, _, _) = verify_response(&url, response, Some(OFFICIAL_PUBLIC_KEY), None)?;
    crate::host::encode(&index)
}

pub(crate) fn verify_response(
    index_url: &str,
    resp: HttpResponse,
    pinned_key: Option<&str>,
    expected_fp: Option<&str>,
) -> Result<(SignedRepoIndex, String, String), HostError> {
    if !(200..300).contains(&resp.status) {
        return Err(HostError::new(
            "http_status",
            format!("HTTP {} fetching {index_url}", resp.status),
        ));
    }
    let index: SignedRepoIndex = serde_json::from_str(&resp.body)
        .map_err(|err| HostError::new("invalid_index", format!("invalid index.json: {err}")))?;
    let (pub_hex, fp) = crypto::verify_index(&index, pinned_key, expected_fp)?;
    Ok((index, pub_hex, fp))
}

pub(crate) async fn send_get<H: Host>(
    host: &H,
    url: &str,
    accept: Option<&str>,
    auth_header: Option<&str>,
) -> Result<HttpResponse, HostError> {
    let mut headers = BTreeMap::new();
    headers.insert("user-agent".to_owned(), USER_AGENT.to_owned());
    if let Some(acc) = accept.filter(|s| !s.trim().is_empty()) {
        headers.insert("accept".to_owned(), acc.to_owned());
    }
    if let Some(auth) = auth_header {
        headers.insert("authorization".to_owned(), auth.to_owned());
    }
    let req = HttpRequest {
        method: "GET".to_owned(),
        url: url.to_owned(),
        headers,
        body: None,
    };
    call_json(host, services::HTTP, "request", &req).await
}

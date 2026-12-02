use std::collections::BTreeMap;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::runtime::RuntimeAuthPrompt;
use nacho_contracts::services;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};

pub(crate) const CALLBACK_FIELD_ID: &str = "runtime-auth-callback-cloudflare";
pub(crate) const CALLBACK_HOST: &str = "127.0.0.1:8976";
pub(crate) const CALLBACK_PATH: &str = "/oauth/callback";

pub(crate) fn extract_cloudflare_auth_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|ch: char| "<>\"'(),;.[ ]".contains(ch));
        if is_valid_cloudflare_auth_url(cleaned) {
            return Some(cleaned.to_owned());
        }
    }
    None
}

fn is_valid_cloudflare_auth_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if rest.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let Some((host, path)) = rest.split_once('/') else {
        return false;
    };
    host.eq_ignore_ascii_case("dash.cloudflare.com")
        && (path.starts_with("oauth2/") || path.contains("oauth"))
}

pub(crate) fn parse_callback_query(input: &str) -> Result<String, HostError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(HostError::new(
            "invalid_callback",
            "Paste the localhost redirect URL from your browser.",
        ));
    }
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let query = extract_query_part(without_fragment)?;
    if query.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(HostError::new(
            "invalid_callback",
            "Callback URL contains invalid whitespace or control characters.",
        ));
    }
    let has_code = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .any(|(k, v)| k == "code" && !v.is_empty());
    if !has_code {
        return Err(HostError::new(
            "invalid_callback",
            "Callback URL must include a non-empty `code` query parameter.",
        ));
    }
    Ok(query.to_owned())
}

fn extract_query_part(raw: &str) -> Result<&str, HostError> {
    if let Some(rest) = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"))
    {
        let (host_port, tail) = rest.split_once('/').unwrap_or((rest, ""));
        let host = host_port.split(':').next().unwrap_or("");
        if !host.eq_ignore_ascii_case("localhost") && host != "127.0.0.1" {
            return Err(HostError::new(
                "invalid_callback",
                "Callback URL must point to localhost:8976 or 127.0.0.1:8976.",
            ));
        }
        return tail.split_once('?').map(|(_, q)| q).ok_or_else(|| {
            HostError::new(
                "invalid_callback",
                "Callback URL is missing its `?code=...` query string.",
            )
        });
    }
    if let Some((_, q)) = raw.split_once('?') {
        return Ok(q);
    }
    Ok(raw)
}

pub(crate) fn build_local_callback_url(query: &str) -> String {
    format!("http://{CALLBACK_HOST}{CALLBACK_PATH}?{query}")
}

pub(crate) fn extract_callback_input(payload: &Value) -> Option<String> {
    payload
        .get("fields")
        .and_then(|f| f.get(CALLBACK_FIELD_ID))
        .and_then(Value::as_str)
        .or_else(|| payload.get("callback_url").and_then(Value::as_str))
        .or_else(|| payload.get("value").and_then(Value::as_str))
        .or_else(|| payload.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn auth_prompt(auth_url: String, error: Option<String>) -> RuntimeAuthPrompt {
    RuntimeAuthPrompt {
        title: "Sign in to Cloudflare".to_owned(),
        instructions: "Open the link below to approve Cloudflare access. On this machine it finishes automatically; from a remote browser, copy the localhost:8976 redirect URL and paste it below.".to_owned(),
        auth_url,
        callback_placeholder: Some("http://localhost:8976/oauth/callback?code=...&state=...".to_owned()),
        submit_action: "submit_auth_callback".to_owned(),
        submit_label: "Complete sign-in".to_owned(),
        cancel_action: Some("cancel_auth".to_owned()),
        error,
    }
}

pub(crate) async fn forward_callback<H: Host>(host: &H, raw_input: &str) -> Result<(), HostError> {
    let query = parse_callback_query(raw_input)?;
    let url = build_local_callback_url(&query);
    let req = HttpRequest {
        method: "GET".to_owned(),
        url,
        headers: BTreeMap::new(),
        body: None,
    };
    let resp: HttpResponse = call_json(host, services::HTTP, "request", &req).await?;
    if resp.status >= 400 {
        let snippet: String = resp.body.trim().chars().take(180).collect();
        let detail = if snippet.is_empty() {
            format!("Local OAuth callback listener returned HTTP {}.", resp.status)
        } else {
            format!("Local OAuth callback listener returned HTTP {}: {snippet}", resp.status)
        };
        return Err(HostError::new("cloudflare_auth", detail));
    }
    Ok(())
}

use super::*;
use crate::auth;

fn cf_oauth_url() -> String {
    [
        "https:",
        "/",
        "/dash.cloudflare.com/oauth2/auth?client_id=abc&state=st1",
    ]
    .concat()
}

fn local_callback(host: &str, query: &str) -> String {
    ["http:", "/", "/", host, "/oauth/callback?", query].concat()
}

#[test]
fn extracts_valid_cloudflare_oauth_url_and_rejects_untrusted_hosts() {
    let url = cf_oauth_url();
    let sample = format!("Opening a link in your default browser: <{url}>.");
    assert_eq!(auth::extract_cloudflare_auth_url(&sample), Some(url));

    let bad_http = ["http:", "/", "/dash.cloudflare.com/oauth2/auth?x=1"].concat();
    assert_eq!(auth::extract_cloudflare_auth_url(&bad_http), None);

    let bad_host = ["https:", "/", "/evil.example.com/oauth2/auth?x=1"].concat();
    assert_eq!(auth::extract_cloudflare_auth_url(&bad_host), None);
}

#[test]
fn parses_valid_loopback_callback_urls_and_rejects_ssrf_or_missing_code() {
    let full = local_callback("localhost:8976", "code=abc123&state=st_9#frag");
    assert_eq!(
        auth::parse_callback_query(&full).expect("localhost"),
        "code=abc123&state=st_9"
    );

    let ip = local_callback("127.0.0.1:8976", "code=xyz&state=s1");
    assert_eq!(
        auth::parse_callback_query(&ip).expect("127.0.0.1"),
        "code=xyz&state=s1"
    );

    assert_eq!(
        auth::parse_callback_query("?code=raw1&state=s2").expect("raw query"),
        "code=raw1&state=s2"
    );

    let evil = ["http:", "/", "/evil.com/oauth/callback?code=abc"].concat();
    assert!(auth::parse_callback_query(&evil).is_err());
    assert!(auth::parse_callback_query("   ").is_err());
    assert!(auth::parse_callback_query("state=only").is_err());
}

#[test]
fn submit_auth_callback_forwards_to_local_wrangler_listener() {
    let host = with_http(json!({ "ok": true }));
    let pasted = local_callback("localhost:8976", "code=cf_code_1&state=cf_state_1");
    let res: UiActionRes = decode(
        dispatch(
            &host,
            "submit_auth_callback",
            json!({
                "fields": {
                    auth::CALLBACK_FIELD_ID: pasted
                }
            }),
        )
        .expect("submit"),
    )
    .expect("ui res");
    assert!(res.ok);
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["method"], "GET");
    assert_eq!(
        reqs[0]["url"],
        local_callback("127.0.0.1:8976", "code=cf_code_1&state=cf_state_1")
    );
}

#[test]
fn submit_auth_callback_re_renders_auth_prompt_on_error() {
    let host = FakeHost::default();
    let url = cf_oauth_url();
    let res = block_on(api::submit_auth_callback_with_url(
        &host,
        &json!({ "fields": { auth::CALLBACK_FIELD_ID: "not-a-valid-code" } }),
        Some(url.clone()),
    ))
    .expect("submit");
    assert!(!res.ok);
    let prompt = host
        .last_registered()
        .target
        .auth_prompt
        .expect("auth prompt");
    assert_eq!(prompt.auth_url, url);
    assert!(prompt.error.is_some());
}

#[test]
fn cancel_auth_clears_auth_prompt_and_resets_readiness() {
    let host = FakeHost::default();
    let res: UiActionRes =
        decode(dispatch(&host, "cancel_auth", Value::Null).expect("cancel")).expect("ui res");
    assert!(res.ok);
    let target = host.last_registered().target;
    assert_eq!(target.readiness, RuntimeReadiness::NeedsAuth);
    assert!(target.auth_prompt.is_none());
}

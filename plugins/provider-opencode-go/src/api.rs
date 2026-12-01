use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::providers::RegisterProviderReq;
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::preset;
use crate::session;

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    register(host, preset::preset()).await
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    let request = json!({ "id": preset::preset().id });
    let _ = host
        .call(services::PROVIDERS, "unregister_provider", request)
        .await?;
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "complete" => complete(host, decode(input)?).await,
        "list_models" => Ok(json!({ "models": preset::preset().models })),
        _ => Err(unknown(service, method)),
    }
}

async fn register<H: Host>(
    host: &H,
    preset: nacho_contracts::providers::ProviderPreset,
) -> Result<(), HostError> {
    let request = RegisterProviderReq { preset };
    let _ = host
        .call(services::PROVIDERS, "register_provider", encode(&request)?)
        .await?;
    Ok(())
}

async fn complete<H: Host>(host: &H, mut request: CompleteReq) -> Result<Value, HostError> {
    let (protocol, endpoint) = route_model(&request.config.model, request.config.base_url.as_deref());
    request.config.provider = protocol.to_owned();
    request.config.base_url = Some(endpoint);
    let session = session::id(&request);
    request.headers.insert(session::HEADER.to_owned(), session);
    let value = host
        .call(services::LLM, "complete", encode(&request)?)
        .await?;
    let response: CompleteRes = decode(value)?;
    encode(&response)
}

pub(crate) fn route_model(model: &str, configured_base: Option<&str>) -> (&'static str, String) {
    let root = inference_root(configured_base);
    let lower = model.trim().to_ascii_lowercase();
    if uses_anthropic_protocol(&lower) {
        ("anthropic", format!("{root}/anthropic/v1"))
    } else if lower.starts_with("gemini-") {
        ("gemini", format!("{root}/google/v1beta"))
    } else {
        ("openai-compatible", format!("{root}/openai/v1"))
    }
}

fn uses_anthropic_protocol(model: &str) -> bool {
    model.starts_with("claude-")
        || model.starts_with("qwen")
        || matches!(model, "minimax-m2.7" | "minimax-m3")
}

fn inference_root(configured_base: Option<&str>) -> String {
    let Some(raw) = configured_base
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return preset::ROOT_URL.to_owned();
    };
    let trimmed = raw.trim_end_matches('/');
    for suffix in ["/openai/v1", "/anthropic/v1", "/google/v1beta", "/v1"] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            return prefix.to_owned();
        }
    }
    trimmed.to_owned()
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}

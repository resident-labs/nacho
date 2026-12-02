use crate::llm::{ModelConfig, ReasoningEffort};
use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};

pub const DEFAULT_ACCOUNT_ID: &str = "default";

pub fn normalize_account_id(account_id: Option<&str>) -> &str {
    account_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_ACCOUNT_ID)
}

pub fn non_default_account_id(account_id: Option<&str>) -> Option<String> {
    let normalized = normalize_account_id(account_id);
    if normalized == DEFAULT_ACCOUNT_ID {
        None
    } else {
        Some(normalized.to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    RateLimited,
    AuthExpired,
}

impl ProviderErrorKind {
    pub const RATE_LIMITED_CODE: &str = "rate_limited";
    pub const AUTH_EXPIRED_CODE: &str = "auth_expired";

    pub fn code(self) -> &'static str {
        match self {
            Self::RateLimited => Self::RATE_LIMITED_CODE,
            Self::AuthExpired => Self::AUTH_EXPIRED_CODE,
        }
    }

    pub fn from_status(status: u16) -> Option<Self> {
        match status {
            429 => Some(Self::RateLimited),
            401 | 403 => Some(Self::AuthExpired),
            _ => None,
        }
    }

    pub fn from_error_code(code: &str) -> Option<Self> {
        match code.trim() {
            Self::RATE_LIMITED_CODE | "http_429" => Some(Self::RateLimited),
            Self::AUTH_EXPIRED_CODE | "http_401" | "http_403" => Some(Self::AuthExpired),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    #[default]
    Missing,
    Environment,
    Stored,
    NotRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderPreset {
    pub id: String,
    #[serde(default)]
    pub plugin_id: String,
    #[serde(default)]
    pub service: String,
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    pub protocol: String,
    pub default_base_url: String,
    #[serde(default)]
    pub requires_key: bool,
    pub env_var: Option<String>,
    pub models: Vec<String>,
    pub key_source: KeySource,
    #[serde(default)]
    pub base_url_override: Option<String>,
    #[serde(default)]
    pub masked_key: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_reasoning_levels: BTreeMap<String, Vec<ReasoningEffort>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_vision: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterProviderReq {
    pub preset: ProviderPreset,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterProviderReq {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStateRes {
    pub providers: Vec<ProviderPreset>,
    pub active_provider_id: String,
    pub active_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_reasoning_levels: Vec<ReasoningEffort>,
    #[serde(default)]
    pub active_supports_vision: bool,
    pub ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveProviderReq {
    pub provider_id: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectModelReq {
    pub provider_id: String,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetReasoningReq {
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestProviderReq {
    pub provider_id: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestProviderRes {
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ProviderErrorKind>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveModelReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveModelRes {
    pub config: ModelConfig,
    pub provider_label: String,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub context_window: Option<u32>,
    pub ready: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedEnvProvider {
    pub provider_id: String,
    pub env_var: String,
    pub masked_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DetectEnvRes {
    #[serde(default)]
    pub detected: Vec<DetectedEnvProvider>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadEnvKeyReq {
    pub env_var: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadEnvKeyRes {
    pub value: Option<String>,
}

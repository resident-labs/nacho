use crate::exec::ExecBackendHint;
use crate::llm::{ChatMessage, ModelConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum LoopPhase {
    Idle,
    PendingModel,
    PendingExec {
        call_id: String,
        code: String,
        language: String,
        backend: ExecBackendHint,
    },
    Completed {
        answer: String,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopCheckpoint {
    pub session_id: String,
    pub turn_id: u64,
    pub step: u32,
    pub max_steps: u32,
    pub phase: LoopPhase,
    pub messages: Vec<ChatMessage>,
    pub model_config: ModelConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTurnReq {
    pub session_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
    pub model_config: ModelConfig,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default)]
    pub step_budget: Option<u32>,
}

fn default_max_steps() -> u32 {
    12
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeReq {
    pub session_id: String,
    #[serde(default)]
    pub step_budget: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRes {
    pub session_id: String,
    pub turn_id: u64,
    pub step: u32,
    pub phase: LoopPhase,
    pub steps_executed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptSection {
    pub plugin_id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptPayload {
    pub session_id: String,
    #[serde(default)]
    pub sections: Vec<SystemPromptSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreModelMessage {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreModelPayload {
    pub session_id: String,
    pub turn_id: u64,
    pub step: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_system_prompt: Option<String>,
    #[serde(default)]
    pub append: Vec<PreModelMessage>,
}

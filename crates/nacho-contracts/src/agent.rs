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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_on_compaction_indices: Vec<usize>,
    pub model_config: ModelConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_usage: Option<PromptUsage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptUsage {
    pub prompt_tokens: u32,
    pub message_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTurnReq {
    pub session_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::file_store::AttachmentRef>,
    pub model_config: ModelConfig,
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default)]
    pub step_budget: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
}

fn default_max_steps() -> u32 {
    12
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPromptSection {
    pub id: String,
    #[serde(default)]
    pub priority: i32,
    pub content: String,
}

pub const DEFAULT_SYSTEM_PROMPT_BASE: &str = "You are Nacho, an autonomous coding agent. Inspect \
the project before changing it, prefer edit_file for surgical changes, and use available tools to \
verify your work.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemPromptPayload {
    pub session_id: String,
    pub base: String,
    #[serde(default)]
    pub sections: Vec<SystemPromptSection>,
}

impl SystemPromptPayload {
    pub fn initial(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            base: DEFAULT_SYSTEM_PROMPT_BASE.to_owned(),
            sections: Vec::new(),
        }
    }

    pub fn render(&self) -> String {
        let mut sections: Vec<&SystemPromptSection> = self.sections.iter().collect();
        sections.sort_by_key(|section| section.priority);
        let mut parts = Vec::new();
        let base = self.base.trim();
        if !base.is_empty() {
            parts.push(base);
        }
        for section in sections {
            let text = section.content.trim();
            if !text.is_empty() {
                parts.push(text);
            }
        }
        parts.join("\n\n")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreModelMessage {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::file_store::AttachmentRef>,
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expire_on_compact: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreModelPayload {
    pub session_id: String,
    pub turn_id: u64,
    pub step: u32,
    #[serde(default)]
    pub messages: Vec<PreModelMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteerReq {
    pub session_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::file_store::AttachmentRef>,
    #[serde(default = "default_true")]
    pub visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteerRes {
    pub queued: usize,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClearReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearRes {
    pub session_id: String,
    pub cleared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactRes {
    pub session_id: String,
    pub compacted: bool,
    pub messages_before: u32,
    pub messages_after: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostCompactPayload {
    pub session_id: String,
    pub turn_id: u64,
    pub messages_before: u32,
    pub messages_after: u32,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreTurnPayload {
    pub session_id: String,
    pub turn_id: u64,
    pub model_config: ModelConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_loop_service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abort_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalTurnReq {
    pub session_id: String,
    pub turn_id: u64,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub model_config: ModelConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalTurnRes {
    #[serde(default)]
    pub answer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

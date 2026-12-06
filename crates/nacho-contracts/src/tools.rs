use crate::llm::ToolDef;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    #[default]
    All,
    Normal,
    CodemodeOnly,
}

impl ToolMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Normal => "normal",
            Self::CodemodeOnly => "codemode_only",
        }
    }

    pub fn allows_tool(self, tool_name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Normal => tool_name != "code_exec",
            Self::CodemodeOnly => tool_name == "code_exec",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSessionToolModeReq {
    pub session_id: String,
    pub mode: ToolMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetSessionToolModeReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionToolModeRes {
    pub session_id: String,
    pub mode: ToolMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterToolReq {
    pub plugin_id: String,
    pub service: String,
    pub def: ToolDef,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListToolsReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListToolsRes {
    pub tools: Vec<ToolDef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeToolReq {
    pub session_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeToolRes {
    pub ok: bool,
    pub summary: String,
    pub output: String,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub additions: u32,
    #[serde(default)]
    pub deletions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_used: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::llm::ImageAttachment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreInvokePayload {
    pub session_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<InvokeToolRes>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelTurnReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnStatusReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnStatusRes {
    pub session_id: String,
    pub running: bool,
    pub step: u32,
    #[serde(default)]
    pub detail: Option<String>,
}

mod nodes;
mod style;
mod suggest;

pub use nodes::*;
pub use style::*;
pub use suggest::*;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiSurface {
    pub id: String,
    pub plugin_id: String,
    pub service: String,
    #[serde(default)]
    pub priority: i32,
    pub root: UiNode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterUiProviderReq {
    pub id: String,
    pub plugin_id: String,
    pub service: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiRenderReq {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetThemePatchReq {
    pub plugin_id: String,
    #[serde(default)]
    pub priority: i32,
    pub patch: ThemePatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetLayoutPatchReq {
    pub plugin_id: String,
    #[serde(default)]
    pub priority: i32,
    pub patch: LayoutPatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeybindingScope {
    Global,
    #[default]
    OutsideInputs,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiKeybinding {
    pub id: String,
    #[serde(default)]
    pub plugin_id: String,
    pub chord: String,
    #[serde(default)]
    pub scope: KeybindingScope,
    pub service: String,
    pub action_id: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisterKeybindingsReq {
    pub plugin_id: String,
    #[serde(default)]
    pub bindings: Vec<UiKeybinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnregisterPluginUiReq {
    pub plugin_id: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UiSnapshot {
    #[serde(default)]
    pub root: Option<UiNode>,
    #[serde(default)]
    pub surfaces: Vec<UiSurface>,
    #[serde(default)]
    pub theme: ThemePatch,
    #[serde(default)]
    pub layout: LayoutPatch,
    #[serde(default)]
    pub keybindings: Vec<UiKeybinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiActionReq {
    pub surface_id: String,
    pub plugin_id: String,
    pub service: String,
    pub action_id: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiActionRes {
    pub ok: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
}

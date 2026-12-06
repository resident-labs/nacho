use serde::{Deserialize, Serialize};

use super::style::*;
use super::suggest::SuggestGroup;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollMode {
    #[default]
    Standard,
    VirtualizedTop,
    VirtualizedTail,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiActionTarget {
    pub service: String,
    #[serde(default)]
    pub plugin_id: String,
    pub action_id: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

fn default_split_ratio() -> u8 {
    50
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiNode {
    Box {
        #[serde(default)]
        style: NodeStyle,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Clickable {
        id: String,
        #[serde(default)]
        style: NodeStyle,
        #[serde(default)]
        active: bool,
        #[serde(default)]
        service: String,
        #[serde(default)]
        plugin_id: String,
        action_id: String,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        children: Vec<UiNode>,
        #[serde(default)]
        context_menu: Vec<DropdownItem>,
    },
    Scroll {
        id: String,
        #[serde(default)]
        style: NodeStyle,
        #[serde(default)]
        mode: ScrollMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_near_start: Option<UiActionTarget>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_near_end: Option<UiActionTarget>,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Overlay {
        id: String,
        #[serde(default)]
        dim_backdrop: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dismiss: Option<UiActionTarget>,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    SplitPane {
        id: String,
        #[serde(default)]
        axis: Axis,
        #[serde(default = "default_split_ratio")]
        initial_ratio_pct: u8,
        #[serde(default)]
        min_first_px: u16,
        #[serde(default)]
        min_second_px: u16,
        first: Box<UiNode>,
        second: Box<UiNode>,
    },
    Spacer,
    Column {
        #[serde(default)]
        gap: u16,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Row {
        #[serde(default)]
        gap: u16,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Grid {
        columns: u8,
        #[serde(default)]
        gap: u16,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Spinner {
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        size: Option<u16>,
    },
    Dropdown {
        id: String,
        label: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        avatar: Option<String>,
        #[serde(default)]
        status_tone: Option<UiTone>,
        #[serde(default)]
        variant: ButtonVariant,
        #[serde(default)]
        trigger_style: DropdownTriggerStyle,
        #[serde(default)]
        placement: MenuPlacement,
        #[serde(default)]
        menu_animation: Option<AnimationSpec>,
        #[serde(default)]
        search: DropdownSearch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom_action: Option<UiActionTarget>,
        #[serde(default)]
        items: Vec<DropdownItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        side_panel: Option<DropdownSidePanel>,
    },
    Card {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        tone: UiTone,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    Text {
        value: String,
        #[serde(default)]
        tone: UiTone,
        #[serde(default)]
        bold: bool,
    },
    SelectableText {
        id: String,
        value: String,
        #[serde(default)]
        size: TextSize,
        #[serde(default)]
        tone: UiTone,
    },
    RichText {
        value: String,
        #[serde(default)]
        size: TextSize,
        #[serde(default)]
        tone: UiTone,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        mono: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size_px: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weight: Option<FontWeightSpec>,
    },
    Markdown {
        id: String,
        content: String,
        #[serde(default)]
        stream_smooth: bool,
    },
    Icon {
        name: String,
        #[serde(default)]
        size: Option<u16>,
        #[serde(default)]
        tone: UiTone,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    Image {
        id: String,
        source: ImageSourceSpec,
        #[serde(default)]
        width: Option<u16>,
        #[serde(default)]
        height: Option<u16>,
        #[serde(default)]
        radius: Option<u16>,
        #[serde(default)]
        fit: ImageFit,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
        #[serde(default)]
        lightbox: bool,
    },
    Avatar {
        asset: String,
        #[serde(default)]
        size: Option<u16>,
        #[serde(default)]
        rounded: Option<u16>,
    },
    StatusDot {
        #[serde(default)]
        tone: UiTone,
        #[serde(default)]
        size: Option<u16>,
    },
    Code {
        value: String,
        #[serde(default)]
        language: Option<String>,
    },
    DiffView {
        path: String,
        #[serde(default)]
        additions: u32,
        #[serde(default)]
        deletions: u32,
        #[serde(default)]
        lines: Vec<DiffLine>,
    },
    Badge {
        label: String,
        #[serde(default)]
        tone: UiTone,
    },
    Button {
        label: String,
        action_id: String,
        #[serde(default)]
        tone: UiTone,
        #[serde(default)]
        payload: serde_json::Value,
    },
    ActionButton {
        id: String,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        tooltip: Option<String>,
        #[serde(default)]
        variant: ButtonVariant,
        #[serde(default)]
        service: String,
        #[serde(default)]
        plugin_id: String,
        action_id: String,
        #[serde(default)]
        payload: serde_json::Value,
        #[serde(default)]
        field_ids: Vec<String>,
        #[serde(default)]
        disabled: bool,
    },
    ListItem {
        id: String,
        #[serde(default)]
        icon: Option<String>,
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        trailing: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        active: bool,
        #[serde(default)]
        service: String,
        #[serde(default)]
        plugin_id: String,
        action_id: String,
        #[serde(default)]
        payload: serde_json::Value,
    },
    ToggleSwitch {
        id: String,
        #[serde(default)]
        label: Option<String>,
        checked: bool,
        #[serde(default)]
        service: String,
        #[serde(default)]
        plugin_id: String,
        action_id: String,
        #[serde(default)]
        payload: serde_json::Value,
    },
    Collapsible {
        id: String,
        title: String,
        #[serde(default)]
        subtitle: Option<String>,
        #[serde(default)]
        trailing: Option<String>,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        tone: UiTone,
        #[serde(default)]
        default_open: bool,
        #[serde(default)]
        live: bool,
        #[serde(default)]
        children: Vec<UiNode>,
    },
    TextInput {
        field_id: String,
        #[serde(default)]
        placeholder: String,
        #[serde(default)]
        value: String,
        #[serde(default)]
        icon: Option<String>,
        #[serde(default)]
        shortcut_hint: Option<String>,
        #[serde(default)]
        masked: bool,
        #[serde(default)]
        service: String,
        #[serde(default)]
        plugin_id: String,
        #[serde(default)]
        submit_action: Option<String>,
    },
    Composer {
        field_id: String,
        #[serde(default)]
        placeholder: String,
        #[serde(default)]
        service: String,
        #[serde(default)]
        plugin_id: String,
        action_id: String,
        #[serde(default)]
        supports_attachments: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment_scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachment_hint: Option<String>,
        #[serde(default)]
        bottom_left: Vec<UiNode>,
        #[serde(default)]
        bottom_right: Vec<UiNode>,
        #[serde(default)]
        suggest: Vec<SuggestGroup>,
    },
    ImageGallery {
        id: String,
        #[serde(default)]
        images: Vec<crate::llm::ImageAttachment>,
        #[serde(default)]
        thumb_size: Option<u16>,
    },
    FilePreview {
        id: String,
        url: String,
        name: String,
        #[serde(default)]
        mime_type: String,
        #[serde(default)]
        size_bytes: u64,
        #[serde(default)]
        kind: String,
        #[serde(default = "default_true")]
        rendered: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_url: Option<String>,
    },
    KeyValue {
        key: String,
        value: String,
    },
    Progress {
        value: u32,
        max: u32,
        #[serde(default)]
        label: Option<String>,
    },
    WindowControls,
    Divider,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ThemePatch {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub canvas: Option<String>,
    #[serde(default)]
    pub surface: Option<String>,
    #[serde(default)]
    pub panel: Option<String>,
    #[serde(default)]
    pub hover: Option<String>,
    #[serde(default)]
    pub code_bg: Option<String>,
    #[serde(default)]
    pub user_bubble: Option<String>,
    #[serde(default)]
    pub border: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub muted: Option<String>,
    #[serde(default)]
    pub accent: Option<String>,
    #[serde(default)]
    pub success: Option<String>,
    #[serde(default)]
    pub warning: Option<String>,
    #[serde(default)]
    pub danger: Option<String>,
    #[serde(default)]
    pub radius: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LayoutPatch {
    #[serde(default)]
    pub use_system_titlebar: Option<bool>,
}

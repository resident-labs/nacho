mod refresh_gate;
mod state;
mod sync;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use gpui::{
    AppContext as _, Context, Entity, FocusHandle, FontWeight, Image, ImageFormat,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render, Styled as _,
    Window, WindowDecorations, div, img, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState, TextareaState};
use gpui_component::text::{TextViewState, TextViewStyle};
use gpui_component::{Disableable as _, Sizable as _, Size, h_flex, v_flex};
use nacho_contracts::ui::{DropdownItem, SuggestGroup, UiActionReq, UiNode, UiSnapshot};
use tokio::sync::{mpsc, watch};

use crate::client::{DEFAULT_LOCAL_RPC_URL, EndpointKind, NachoClient};
use crate::media::{self, LightboxState, PendingFile, PendingImage};
use crate::render_chat_list::VirtualScrollEntry;
use crate::render_content::{build_markdown_style, escape_plain_html};
use crate::suggest::SuggestPopup;
use crate::theme::{NachoPalette, NachoThemeMode};
use crate::transport::{LaunchMode, RefreshSignal, UiTransport};
use crate::ui_renderer::render_ui_root;

#[cfg(test)]
use self::sync::is_session_update;
use self::sync::{run_ws_listener, ws_target_for};

const NACHO_LOGO_BYTES: &[u8] = include_bytes!("../../../../assets/nacho-logo.png");
const NACHO_SPINNER_BYTES: &[u8] = include_bytes!("../../../../assets/nacho-spinner.webp");

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Error(String),
}

impl ConnectionStatus {
    pub fn summary(&self) -> String {
        match self {
            Self::Disconnected => "Offline".to_owned(),
            Self::Connecting => "Connecting...".to_owned(),
            Self::Connected => "Connected".to_owned(),
            Self::Error(err) => format!("Error: {err}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WsTarget {
    LocalWs(String),
    PollRemote,
}

pub struct TextInputSpec<'a> {
    pub field_id: &'a str,
    pub placeholder: &'a str,
    pub initial_value: &'a str,
    pub masked: bool,
    pub service: &'a str,
    pub plugin_id: &'a str,
    pub submit_action: Option<&'a str>,
}

pub struct ComposerSpec<'a> {
    pub field_id: &'a str,
    pub placeholder: &'a str,
    pub service: &'a str,
    pub plugin_id: &'a str,
    pub action_id: &'a str,
}

type ModeSetup = (
    Option<Arc<UiTransport>>,
    Option<Entity<InputState>>,
    Option<watch::Sender<Option<WsTarget>>>,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DragState {
    #[default]
    Idle,
    Armed,
}

#[derive(Debug, Clone)]
pub struct ContextMenuState {
    pub id: String,
    pub position: Point<Pixels>,
    pub items: Vec<DropdownItem>,
}

struct CachedTextView {
    raw_text: String,
    is_markdown: bool,
    last_used: u64,
    entity: Entity<TextViewState>,
}

pub struct NachoApp {
    pub runtime: Arc<tokio::runtime::Runtime>,
    pub launch_mode: LaunchMode,
    pub transport: Option<Arc<UiTransport>>,
    pub connection: ConnectionStatus,
    pub ui: UiSnapshot,
    pub ui_root: Option<Arc<UiNode>>,
    pub palette: NachoPalette,
    pub markdown_style: TextViewStyle,
    text_view_states: HashMap<String, CachedTextView>,
    text_view_tick: u64,
    pub virtual_scrolls: HashMap<String, VirtualScrollEntry>,
    pub split_ratios: HashMap<String, f32>,
    pub logo_image: Arc<Image>,
    pub spinner_image: Arc<Image>,
    pub text_inputs: HashMap<String, Entity<InputState>>,
    pub masked_text_inputs: HashSet<String>,
    pub composers: HashMap<String, Entity<TextareaState>>,
    pub composer_attachments: HashMap<String, Vec<PendingImage>>,
    pub composer_files: HashMap<String, Vec<PendingFile>>,
    pub composer_supports_attachments: HashMap<String, bool>,
    pub composer_scopes: HashMap<String, String>,
    pub composer_submits: HashSet<(String, String)>,
    pub composer_suggest: HashMap<String, Vec<SuggestGroup>>,
    pub suggest_popup: Option<SuggestPopup>,
    pub image_cache: HashMap<String, Arc<Image>>,
    pub remote_images: crate::remote_image::RemoteImageCache,
    pub file_previews: HashMap<String, crate::file_preview::CachedFilePreview>,
    pub lightbox: Option<LightboxState>,
    next_attachment_id: u64,
    pub disclosures: HashMap<String, bool>,
    pub disclosure_epochs: HashMap<String, u64>,
    pub collapsing_disclosures: HashMap<String, u64>,
    pub open_dropdown: Option<String>,
    pub dropdown_search: Option<(String, Entity<InputState>)>,
    pub dropdown_enter_action: Option<UiActionReq>,
    pub dropdown_group: HashMap<String, Option<String>>,
    pub open_context_menu: Option<ContextMenuState>,
    stream_target: String,
    stream_total_chars: usize,
    stream_shown_chars: usize,
    stream_anim_active: bool,
    last_system_titlebar: Option<bool>,
    pub window_drag: DragState,
    pub focus_handle: FocusHandle,
    pub fallback_endpoint_input: Option<Entity<InputState>>,
    ws_target_tx: Option<watch::Sender<Option<WsTarget>>>,
    notify_tx: mpsc::UnboundedSender<RefreshSignal>,
    snapshot_gen: Arc<AtomicU64>,
    applied_gen: u64,
    action_in_flight: Arc<AtomicU64>,
}

impl NachoApp {
    pub fn new(
        runtime: Arc<tokio::runtime::Runtime>,
        launch_mode: LaunchMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        let mut app = Self::build_initial(runtime, &launch_mode, &notify_tx, window, cx);
        app.spawn_refresh_loop(notify_rx, cx);
        app.begin_initial_sync(launch_mode, cx);
        app
    }

    fn build_initial(
        runtime: Arc<tokio::runtime::Runtime>,
        launch_mode: &LaunchMode,
        notify_tx: &mpsc::UnboundedSender<RefreshSignal>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (logo_image, spinner_image) = load_brand_images();
        let (transport, fallback_endpoint_input, ws_target_tx) =
            setup_mode_transport(&runtime, launch_mode, notify_tx, window, cx);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let palette = NachoPalette::for_mode(NachoThemeMode::Dark);
        Self {
            runtime,
            launch_mode: launch_mode.clone(),
            transport,
            connection: ConnectionStatus::Connecting,
            ui: UiSnapshot::default(),
            ui_root: None,
            palette,
            markdown_style: build_markdown_style(palette),
            text_view_states: HashMap::new(),
            text_view_tick: 0,
            virtual_scrolls: HashMap::new(),
            split_ratios: HashMap::new(),
            logo_image,
            spinner_image,
            text_inputs: HashMap::new(),
            masked_text_inputs: HashSet::new(),
            composers: HashMap::new(),
            composer_attachments: HashMap::new(),
            composer_files: HashMap::new(),
            composer_supports_attachments: HashMap::new(),
            composer_scopes: HashMap::new(),
            composer_submits: HashSet::new(),
            composer_suggest: HashMap::new(),
            suggest_popup: None,
            image_cache: HashMap::new(),
            remote_images: crate::remote_image::RemoteImageCache::new(),
            file_previews: HashMap::new(),
            lightbox: None,
            next_attachment_id: 1,
            disclosures: HashMap::new(),
            disclosure_epochs: HashMap::new(),
            collapsing_disclosures: HashMap::new(),
            open_dropdown: None,
            dropdown_search: None,
            dropdown_enter_action: None,
            dropdown_group: HashMap::new(),
            open_context_menu: None,
            stream_target: String::new(),
            stream_total_chars: 0,
            stream_shown_chars: 0,
            stream_anim_active: false,
            last_system_titlebar: None,
            window_drag: DragState::Idle,
            focus_handle,
            fallback_endpoint_input,
            ws_target_tx,
            notify_tx: notify_tx.clone(),
            snapshot_gen: Arc::new(AtomicU64::new(0)),
            applied_gen: 0,
            action_in_flight: Arc::new(AtomicU64::new(0)),
        }
    }
}

pub fn resolve_theme_mode(snapshot: &UiSnapshot) -> NachoThemeMode {
    match snapshot.theme.mode.as_deref().map(str::trim) {
        Some(m) if m.eq_ignore_ascii_case("light") => NachoThemeMode::Light,
        _ => NachoThemeMode::Dark,
    }
}

fn load_brand_images() -> (Arc<Image>, Arc<Image>) {
    let logo = Arc::new(Image::from_bytes(
        ImageFormat::Png,
        NACHO_LOGO_BYTES.to_vec(),
    ));
    let spinner = Arc::new(Image::from_bytes(
        ImageFormat::Webp,
        NACHO_SPINNER_BYTES.to_vec(),
    ));
    (logo, spinner)
}

fn format_text_view_content(raw_text: &str, is_markdown: bool) -> std::borrow::Cow<'_, str> {
    if is_markdown {
        std::borrow::Cow::Borrowed(raw_text)
    } else {
        std::borrow::Cow::Owned(escape_plain_html(raw_text))
    }
}

fn take_char_prefix(text: &str, count: usize) -> String {
    match text.char_indices().nth(count) {
        Some((byte_idx, _)) => text[..byte_idx].to_owned(),
        None => text.to_owned(),
    }
}

impl Render for NachoApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let want_server = self.ui.layout.use_system_titlebar.unwrap_or(false);
        if self.last_system_titlebar != Some(want_server) {
            self.last_system_titlebar = Some(want_server);
            window.request_decorations(if want_server {
                WindowDecorations::Server
            } else {
                WindowDecorations::Client
            });
        }
        let palette = self.palette;
        let (content, overlays) = if let Some(root) = self.ui_root.clone() {
            render_ui_root(self, &root, palette, window, cx)
        } else {
            let fallback = match &self.launch_mode {
                LaunchMode::InProcess { .. } => {
                    render_in_process_splash(self, palette, cx).into_any_element()
                }
                LaunchMode::Remote(endpoint) => {
                    render_fallback_connect(self, endpoint, palette, cx).into_any_element()
                }
            };
            (fallback, Vec::new())
        };
        let mut root = div()
            .relative()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_root_key_down))
            .child(content)
            .children(overlays);
        if let Some(menu) = self.open_context_menu.clone() {
            root = root.child(crate::render_layout::render_context_menu_overlay(
                &menu, palette, cx,
            ));
        }
        if let Some(lb) = self.lightbox.clone() {
            root = root.child(media::render_lightbox_overlay(&lb, palette, cx));
        }
        root
    }
}

fn setup_mode_transport(
    runtime: &tokio::runtime::Runtime,
    launch_mode: &LaunchMode,
    notify_tx: &mpsc::UnboundedSender<RefreshSignal>,
    window: &mut Window,
    cx: &mut Context<NachoApp>,
) -> ModeSetup {
    let LaunchMode::Remote(endpoint) = launch_mode else {
        return (None, None, None);
    };
    let initial_url = endpoint.display_url().to_owned();
    let input = cx.new(|cx| {
        let mut state = InputState::new(window, cx).placeholder(DEFAULT_LOCAL_RPC_URL);
        state.set_value(initial_url, window, cx);
        state
    });
    cx.subscribe_in(&input, window, NachoApp::on_fallback_enter)
        .detach();
    let transport = Arc::new(UiTransport::Remote {
        client: Arc::new(NachoClient::new()),
        endpoint: endpoint.clone(),
    });
    let (ws_target_tx, ws_target_rx) = watch::channel(ws_target_for(endpoint));
    runtime.spawn(run_ws_listener(ws_target_rx, notify_tx.clone()));
    (Some(transport), Some(input), Some(ws_target_tx))
}

fn render_in_process_splash(
    app: &NachoApp,
    palette: NachoPalette,
    cx: &mut Context<NachoApp>,
) -> impl IntoElement {
    let mut card = v_flex()
        .items_center()
        .gap_3()
        .max_w(px(360.))
        .child(img(app.logo_image.clone()).size(px(64.)).rounded(px(16.)))
        .child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child("Nacho"),
        );

    if let ConnectionStatus::Error(err) = &app.connection {
        card = card
            .child(div().text_xs().text_color(palette.failed_fg).child(err.clone()))
            .child(
                Button::new("in-process-retry")
                    .primary()
                    .with_size(Size::Small)
                    .label("Retry")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_snapshot(cx);
                    })),
            );
    } else {
        card = card.child(div().text_xs().text_color(palette.muted).child("Starting..."));
    }

    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .bg(palette.canvas)
        .text_color(palette.text)
        .p_6()
        .child(card)
}

fn render_fallback_connect(
    app: &NachoApp,
    endpoint: &EndpointKind,
    palette: NachoPalette,
    cx: &mut Context<NachoApp>,
) -> impl IntoElement {
    let mut panel = v_flex()
        .w(px(420.))
        .p_6()
        .gap_4()
        .rounded(px(14.))
        .bg(palette.panel)
        .border_1()
        .border_color(palette.border)
        .child(render_fallback_header(app, palette))
        .child(
            div()
                .text_xs()
                .text_color(palette.muted)
                .child(format!("Endpoint ({})", endpoint.display_url())),
        );
    if let Some(input) = app.fallback_endpoint_input.as_ref() {
        panel = panel.child(render_fallback_form(app, input, cx));
    }

    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .bg(palette.canvas)
        .text_color(palette.text)
        .p_6()
        .child(panel)
}

fn render_fallback_header(app: &NachoApp, palette: NachoPalette) -> impl IntoElement {
    let dot_color = match &app.connection {
        ConnectionStatus::Connected => palette.active_fg,
        ConnectionStatus::Connecting => palette.pending_fg,
        ConnectionStatus::Disconnected => palette.muted,
        ConnectionStatus::Error(_) => palette.failed_fg,
    };
    let status_text = match &app.connection {
        ConnectionStatus::Connected => "Connected (awaiting UI root)".to_owned(),
        other => other.summary(),
    };
    h_flex()
        .items_center()
        .gap_3()
        .child(img(app.logo_image.clone()).size(px(48.)).rounded(px(12.)))
        .child(
            v_flex()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text)
                        .child("Nacho"),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size(px(8.))
                                .rounded(px(99.))
                                .flex_shrink_0()
                                .bg(dot_color),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.muted)
                                .truncate()
                                .child(status_text),
                        ),
                ),
        )
}

fn render_fallback_form(
    app: &NachoApp,
    input: &Entity<InputState>,
    cx: &mut Context<NachoApp>,
) -> impl IntoElement {
    let is_connecting = matches!(app.connection, ConnectionStatus::Connecting);
    h_flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(input).with_size(Size::Small)),
        )
        .child(
            Button::new("fallback-connect")
                .primary()
                .with_size(Size::Small)
                .disabled(is_connecting)
                .label(if is_connecting {
                    "Connecting"
                } else {
                    "Connect"
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.connect_from_fallback(cx);
                })),
        )
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_light_and_dark_theme_modes_from_snapshot() {
        let mut snap = UiSnapshot::default();
        assert_eq!(resolve_theme_mode(&snap), NachoThemeMode::Dark);
        snap.theme.mode = Some("light".to_owned());
        assert_eq!(resolve_theme_mode(&snap), NachoThemeMode::Light);
        snap.theme.mode = Some(" LIGHT ".to_owned());
        assert_eq!(resolve_theme_mode(&snap), NachoThemeMode::Light);
        snap.theme.mode = Some("dark".to_owned());
        assert_eq!(resolve_theme_mode(&snap), NachoThemeMode::Dark);
    }

    #[test]
    fn detects_session_update_notifications() {
        assert!(is_session_update(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1"}}"#
        ));
        assert!(!is_session_update(
            r#"{"jsonrpc":"2.0","method":"other/event","params":{}}"#
        ));
        assert!(!is_session_update("not-json"));
    }

    #[test]
    fn spinner_webp_decodes_as_multi_frame_animation() {
        let image = Image::from_bytes(ImageFormat::Webp, NACHO_SPINNER_BYTES.to_vec());
        let render = image.to_image_data(gpui::SvgRenderer::new(Arc::new(())));
        assert!(render.is_ok());
        if let Ok(data) = render {
            assert_eq!(data.frame_count(), 60);
        }
    }
}

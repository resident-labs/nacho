use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use gpui::{Context, Entity, Focusable as _, KeyDownEvent, Window};
use gpui_component::input::{InputEvent, InputState};
use nacho_contracts::ui::{UiActionReq, UiSnapshot};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::client::{ClientError, EndpointKind, NachoClient};
use crate::render_chat_list::{
    VirtualSyncOutcome, sync_virtual_scrolls, take_virtual_scrolls,
};
use crate::render_content::build_markdown_style;
use crate::theme::{NachoPalette, apply_gpui_theme_with_patch};
use crate::transport::{LaunchMode, RefreshSignal, UiTransport, boot_in_process};

use super::{ConnectionStatus, NachoApp, WsTarget, resolve_theme_mode};

impl NachoApp {
    pub(super) fn begin_initial_sync(&mut self, launch_mode: LaunchMode, cx: &mut Context<Self>) {
        match launch_mode {
            LaunchMode::InProcess { db_path, safe_mode } => {
                self.start_in_process_boot(db_path, safe_mode, cx)
            }
            LaunchMode::Remote(_) => self.refresh_snapshot(cx),
        }
    }

    fn start_in_process_boot(
        &mut self,
        db_path: Option<PathBuf>,
        safe_mode: bool,
        cx: &mut Context<Self>,
    ) {
        let runtime = Arc::clone(&self.runtime);
        let notify_tx = self.notify_tx.clone();
        self.connection = ConnectionStatus::Connecting;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = run_on_tokio(&runtime, async move {
                let transport = Arc::new(boot_in_process(db_path, safe_mode, notify_tx).await?);
                let snapshot = transport.get_ui_snapshot().await;
                Ok((transport, snapshot))
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((transport, snapshot_res)) => {
                        this.transport = Some(transport);
                        this.apply_snapshot_result(snapshot_res, cx);
                    }
                    Err(err) => {
                        this.connection = ConnectionStatus::Error(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn on_fallback_enter(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::PressEnter { .. }) {
            self.connect_from_fallback(cx);
        }
    }

    pub fn connect_from_fallback(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.fallback_endpoint_input.as_ref() else {
            return;
        };
        let raw = input.read(cx).value().trim().to_owned();
        let endpoint = EndpointKind::from_input(&raw);
        let client = match self.transport.as_deref() {
            Some(UiTransport::Remote { client, .. }) => Arc::clone(client),
            _ => Arc::new(NachoClient::new()),
        };
        self.launch_mode = LaunchMode::Remote(endpoint.clone());
        self.transport = Some(Arc::new(UiTransport::Remote {
            client,
            endpoint: endpoint.clone(),
        }));
        if let Some(tx) = &self.ws_target_tx {
            let _ = tx.send(ws_target_for(&endpoint));
        }
        self.refresh_snapshot(cx);
    }

    pub fn refresh_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some(transport) = self.transport.as_ref().map(Arc::clone) else {
            if let LaunchMode::InProcess { db_path, safe_mode } = self.launch_mode.clone() {
                self.start_in_process_boot(db_path, safe_mode, cx);
            }
            return;
        };
        let runtime = Arc::clone(&self.runtime);
        let seq = self.snapshot_gen.fetch_add(1, Ordering::SeqCst) + 1;

        if self.ui_root.is_none() {
            self.connection = ConnectionStatus::Connecting;
            cx.notify();
        }

        cx.spawn(async move |this, cx| {
            let result =
                run_on_tokio(&runtime, async move { transport.get_ui_snapshot().await }).await;
            let _ = this.update(cx, |this, cx| {
                if this.apply_snapshot_if_newer(seq, result, cx) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn dispatch_ui_action(&mut self, req: UiActionReq, cx: &mut Context<Self>) {
        if req.service == "client.clipboard" {
            if let Some(text) = req.payload.get("text").and_then(Value::as_str) {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
            }
            return;
        }
        if self
            .composer_submits
            .iter()
            .any(|(service, action_id)| *service == req.service && *action_id == req.action_id)
        {
            self.arm_chat_follow();
        }
        let Some(transport) = self.transport.as_ref().map(Arc::clone) else {
            return;
        };
        let runtime = Arc::clone(&self.runtime);
        let snapshot_gen = Arc::clone(&self.snapshot_gen);
        let action_in_flight = Arc::clone(&self.action_in_flight);
        let notify_tx = self.notify_tx.clone();
        let suppresses_burst = !matches!(
            req.action_id.as_str(),
            "send_prompt" | "send_quick_prompt" | "resume" | "sign_in"
        );
        if suppresses_burst {
            action_in_flight.fetch_add(1, Ordering::SeqCst);
        }

        cx.spawn(async move |this, cx| {
            let seq = snapshot_gen.fetch_add(1, Ordering::SeqCst) + 1;
            let result = run_on_tokio(&runtime, async move {
                let res = transport.dispatch_ui_action(&req).await;
                let snapshot_started = Instant::now();
                let snap = match res {
                    Ok(_) => transport.get_ui_snapshot().await,
                    Err(err) => Err(err),
                };
                if suppresses_burst {
                    action_in_flight.fetch_sub(1, Ordering::SeqCst);
                    let _ = notify_tx.send(RefreshSignal::ActionFinished { snapshot_started });
                }
                snap
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.apply_snapshot_if_newer(seq, result, cx) {
                    cx.notify();
                }
            });
        })
        .detach();
    }


    pub(super) fn spawn_refresh_loop(
        &self,
        mut notify_rx: mpsc::UnboundedReceiver<RefreshSignal>,
        cx: &mut Context<Self>,
    ) {
        let runtime = Arc::clone(&self.runtime);
        let snapshot_gen = Arc::clone(&self.snapshot_gen);
        let action_in_flight = Arc::clone(&self.action_in_flight);
        cx.spawn(async move |this, cx| {
            let min_gap = Duration::from_millis(24);
            let mut last_fetch: Option<Instant> = None;
            let mut gate = RefreshGate::default();
            while let Some(first) = notify_rx.recv().await {
                let mut signals = vec![first];
                if let Some(prev) = last_fetch {
                    let elapsed = prev.elapsed();
                    if elapsed < min_gap {
                        cx.background_executor().timer(min_gap - elapsed).await;
                    }
                }
                while let Ok(sig) = notify_rx.try_recv() {
                    signals.push(sig);
                }
                let in_flight = action_in_flight.load(Ordering::SeqCst) > 0;
                if !gate.wants_snapshot(&signals, in_flight) {
                    continue;
                }
                let Ok(transport) = this.read_with(cx, |this, _| this.transport.clone()) else {
                    break;
                };
                let Some(transport) = transport else {
                    continue;
                };
                last_fetch = Some(Instant::now());
                gate.covered_until = last_fetch;
                let seq = snapshot_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let result =
                    run_on_tokio(&runtime, async move { transport.get_ui_snapshot().await }).await;
                if this
                    .update(cx, |this, cx| {
                        if this.apply_snapshot_if_newer(seq, result, cx) {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_snapshot_if_newer(
        &mut self,
        seq: u64,
        result: Result<UiSnapshot, ClientError>,
        cx: &mut Context<Self>,
    ) -> bool {
        if seq < self.applied_gen {
            return false;
        }
        self.applied_gen = seq;
        self.apply_snapshot_result(result, cx)
    }

    fn apply_snapshot_result(
        &mut self,
        result: Result<UiSnapshot, ClientError>,
        cx: &mut Context<Self>,
    ) -> bool {
        match result {
            Ok(mut snapshot) => {
                let mut next_root = snapshot.root.take();
                let next_scrolls = next_root
                    .as_mut()
                    .map(take_virtual_scrolls)
                    .unwrap_or_default();
                let theme_changed = self.ui_root.is_none() || self.ui.theme != snapshot.theme;
                let root_changed = self.ui_root.as_deref() != next_root.as_ref();
                let scroll_sync = sync_virtual_scrolls(&mut self.virtual_scrolls, next_scrolls);
                let meta_changed = self.ui.layout != snapshot.layout
                    || self.ui.surfaces != snapshot.surfaces
                    || self.ui.keybindings != snapshot.keybindings;
                if self.connection == ConnectionStatus::Connected
                    && !theme_changed
                    && !root_changed
                    && scroll_sync == VirtualSyncOutcome::Unchanged
                    && !meta_changed
                {
                    return false;
                }
                self.connection = ConnectionStatus::Connected;
                self.ui = snapshot;
                if theme_changed {
                    let mode = resolve_theme_mode(&self.ui);
                    self.palette = NachoPalette::for_mode(mode).apply_patch(&self.ui.theme);
                    self.markdown_style = build_markdown_style(self.palette);
                    apply_gpui_theme_with_patch(mode, &self.ui.theme, cx);
                }
                if scroll_sync == VirtualSyncOutcome::Reset {
                    self.text_view_states.clear();
                }
                if root_changed {
                    self.ui_root = next_root.map(Arc::new);
                }
                true
            }
            Err(err) => {
                let next = ConnectionStatus::Error(err.to_string());
                if self.connection == next {
                    return false;
                }
                self.connection = next;
                true
            }
        }
    }

    fn any_text_input_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.text_inputs
            .values()
            .any(|state| state.read(cx).focus_handle(cx).is_focused(window))
            || self
                .composers
                .values()
                .any(|state| state.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(super) fn on_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        if self.lightbox.is_some() {
            if key.eq_ignore_ascii_case("escape") {
                self.close_lightbox(cx);
            } else if key.eq_ignore_ascii_case("left") {
                self.step_lightbox(-1, cx);
            } else if key.eq_ignore_ascii_case("right") {
                self.step_lightbox(1, cx);
            }
            return;
        }
        if key.eq_ignore_ascii_case("escape") {
            if self.open_context_menu.is_some() {
                self.close_context_menu(cx);
                return;
            }
            if self.open_dropdown.is_some() {
                self.close_dropdown(cx);
                return;
            }
        }
        let input_focused = self.any_text_input_focused(window, cx);
        if let Some(binding) =
            crate::keybindings::match_keybinding(&self.ui.keybindings, key, mods, input_focused)
        {
            let req = UiActionReq {
                surface_id: binding.id.clone(),
                plugin_id: binding.plugin_id.clone(),
                service: binding.service.clone(),
                action_id: binding.action_id.clone(),
                payload: binding.payload.clone(),
            };
            self.dispatch_ui_action(req, cx);
        }
    }
}

pub(super) fn ws_target_for(endpoint: &EndpointKind) -> Option<WsTarget> {
    match endpoint {
        EndpointKind::Local(_) => endpoint.ws_url().map(WsTarget::LocalWs),
        EndpointKind::RemoteHttp { .. } => Some(WsTarget::PollRemote),
    }
}

pub(super) async fn run_ws_listener(
    mut target_rx: watch::Receiver<Option<WsTarget>>,
    notify_tx: mpsc::UnboundedSender<RefreshSignal>,
) {
    loop {
        let current = target_rx.borrow_and_update().clone();
        match current {
            None => {
                if target_rx.changed().await.is_err() {
                    break;
                }
            }
            Some(WsTarget::LocalWs(url)) => {
                if !listen_ws_until_change(&url, &mut target_rx, &notify_tx).await {
                    break;
                }
            }
            Some(WsTarget::PollRemote) => {
                if !poll_until_change(&mut target_rx, &notify_tx).await {
                    break;
                }
            }
        }
    }
}

async fn listen_ws_until_change(
    ws_url: &str,
    target_rx: &mut watch::Receiver<Option<WsTarget>>,
    notify_tx: &mpsc::UnboundedSender<RefreshSignal>,
) -> bool {
    let mut backoff_ms = 500_u64;
    loop {
        tokio::select! {
            changed = target_rx.changed() => return changed.is_ok(),
            conn = tokio_tungstenite::connect_async(ws_url) => {
                if let Ok((mut stream, _)) = conn {
                    backoff_ms = 500;
                    let _ = notify_tx.send(RefreshSignal::Event(Instant::now()));
                    if !read_ws_frames(&mut stream, target_rx, notify_tx).await {
                        return false;
                    }
                    if target_rx.has_changed().unwrap_or(false) {
                        return true;
                    }
                }
            }
        }
        tokio::select! {
            changed = target_rx.changed() => return changed.is_ok(),
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                backoff_ms = (backoff_ms * 2).min(5_000);
            }
        }
    }
}

async fn read_ws_frames<S>(
    stream: &mut S,
    target_rx: &mut watch::Receiver<Option<WsTarget>>,
    notify_tx: &mpsc::UnboundedSender<RefreshSignal>,
) -> bool
where
    S: futures_util::Stream<
            Item = Result<Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    loop {
        tokio::select! {
            changed = target_rx.changed() => return changed.is_ok(),
            frame = stream.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        if is_session_update(text.as_str()) {
                            let _ = notify_tx.send(RefreshSignal::Event(Instant::now()));
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return true,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn poll_until_change(
    target_rx: &mut watch::Receiver<Option<WsTarget>>,
    notify_tx: &mpsc::UnboundedSender<RefreshSignal>,
) -> bool {
    loop {
        tokio::select! {
            changed = target_rx.changed() => return changed.is_ok(),
            _ = tokio::time::sleep(Duration::from_secs(3)) => {
                let _ = notify_tx.send(RefreshSignal::Event(Instant::now()));
            }
        }
    }
}

pub fn is_session_update(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.get("method").and_then(Value::as_str).map(str::to_owned))
        .as_deref()
        == Some("session/update")
}

async fn run_on_tokio<T: Send + 'static>(
    runtime: &tokio::runtime::Runtime,
    fut: impl Future<Output = Result<T, ClientError>> + Send + 'static,
) -> Result<T, ClientError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    runtime.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.await
        .unwrap_or_else(|_| Err(ClientError::Network("background task dropped".to_owned())))
}

#[derive(Default)]
struct RefreshGate {
    last_event: Option<Instant>,
    covered_until: Option<Instant>,
}

impl RefreshGate {
    fn wants_snapshot(&mut self, signals: &[RefreshSignal], in_flight: bool) -> bool {
        for signal in signals {
            match *signal {
                RefreshSignal::Event(at) => self.last_event = self.last_event.max(Some(at)),
                RefreshSignal::ActionFinished { snapshot_started } => {
                    self.covered_until = self.covered_until.max(Some(snapshot_started));
                }
            }
        }
        !in_flight && self.last_event > self.covered_until
    }
}

#[cfg(test)]
mod refresh_tests {
    use std::time::{Duration, Instant};

    use super::RefreshGate;
    use crate::transport::RefreshSignal::{ActionFinished, Event};

    fn moments() -> (Instant, Instant, Instant) {
        let start = Instant::now();
        (
            start,
            start + Duration::from_millis(5),
            start + Duration::from_millis(10),
        )
    }

    #[test]
    fn an_event_outside_an_action_fetches_once() {
        let mut gate = RefreshGate::default();
        let (at, fetched, _) = moments();
        assert!(gate.wants_snapshot(&[Event(at)], false));
        gate.covered_until = Some(fetched);
        assert!(!gate.wants_snapshot(&[], false));
    }

    #[test]
    fn an_event_before_the_action_snapshot_started_is_covered_by_it() {
        let mut gate = RefreshGate::default();
        let (event, started, _) = moments();
        assert!(!gate.wants_snapshot(&[Event(event)], true));
        let finished = ActionFinished {
            snapshot_started: started,
        };
        assert!(!gate.wants_snapshot(&[finished], false));
    }

    #[test]
    fn an_event_after_the_action_snapshot_started_fetches_when_it_finishes() {
        let mut gate = RefreshGate::default();
        let (_, started, event) = moments();
        assert!(!gate.wants_snapshot(&[Event(event)], true));
        let finished = ActionFinished {
            snapshot_started: started,
        };
        assert!(gate.wants_snapshot(&[finished], false));
    }
}

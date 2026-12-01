use nacho_contracts::ui::{UiNode, UiSurface};
use serde_json::Value;

use crate::api::PRIORITY;
use crate::extensions;
use crate::host::{Host, HostError, encode};
use crate::manifest::{ID, SERVICE};
use crate::nodes;
use crate::state;

pub(crate) const SURFACE_ID: &str = "nacho.ui.shell.window-root";

pub(crate) async fn render<H: Host>(host: &H) -> Result<Value, HostError> {
    let studio = state::load(host).await.unwrap_or_default();
    let main_slot = resolve_main_slot(host, &studio.active_view).await;
    let left_nodes = extensions::render_slot(host, "left_rail")
        .await
        .unwrap_or_default();
    let main_nodes = extensions::render_slot(host, &main_slot)
        .await
        .unwrap_or_default();
    let bar_nodes = extensions::render_slot(host, "status_bar")
        .await
        .unwrap_or_default();
    let overlay_nodes = extensions::render_slot(host, "overlay")
        .await
        .unwrap_or_default();
    let mut stage_children = Vec::new();
    if let Some(main) = nodes::wrap_nodes(main_nodes) {
        stage_children.push(main);
    }
    if let Some(bar) = nodes::wrap_nodes(bar_nodes) {
        stage_children.push(bar);
    }
    let mut root_children: Vec<UiNode> = Vec::new();
    if let Some(left) = nodes::wrap_nodes(left_nodes) {
        root_children.push(left);
    }
    root_children.push(nodes::stage(stage_children));
    root_children.extend(
        overlay_nodes
            .into_iter()
            .filter(|n| !matches!(n, UiNode::Spacer)),
    );
    encode(&UiSurface {
        id: SURFACE_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: PRIORITY,
        root: nodes::root(root_children),
    })
}

async fn resolve_main_slot<H: Host>(host: &H, active_view: &str) -> String {
    let Ok(ext) = extensions::list_extensions(host).await else {
        return "center_stage".to_owned();
    };
    ext.views
        .into_iter()
        .find(|view| view.id == active_view && !view.slot.trim().is_empty())
        .map(|view| view.slot)
        .unwrap_or_else(|| "center_stage".to_owned())
}

use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeColors, NodeStyle, SurfaceBg, TextSize,
    UiNode, UiTone,
};
use serde::Deserialize;
use serde_json::json;

use crate::manifest::SERVICE;
use crate::nodes::{self, Action};
use crate::state::PluginsViewState;

use super::{color_pill, colored_icon_tile};

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct CatalogBundleView {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(default)]
    pub total_size_bytes: u64,
    #[serde(default)]
    pub repo_id: String,
    #[serde(default)]
    pub repo_name: String,
    #[serde(default)]
    pub repo_owner: String,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub installed_count: usize,
    #[serde(default)]
    pub status: String,
}

pub(super) fn matches_bundle(bundle: &CatalogBundleView, view: &PluginsViewState) -> bool {
    let cat = view.category.trim();
    if !cat.is_empty() && cat != "all" && cat != "bundles" && bundle.category != cat {
        return false;
    }
    let query = view.query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    bundle.id.to_ascii_lowercase().contains(&query)
        || bundle.name.to_ascii_lowercase().contains(&query)
        || bundle.summary.to_ascii_lowercase().contains(&query)
        || bundle.repo_name.to_ascii_lowercase().contains(&query)
        || bundle.repo_owner.to_ascii_lowercase().contains(&query)
        || bundle
            .plugins
            .iter()
            .any(|id| id.to_ascii_lowercase().contains(&query))
}

pub(super) fn bundles_section(items: &[&CatalogBundleView]) -> UiNode {
    let header = nodes::row(
        8,
        vec![
            nodes::bold("Bundles", TextSize::Sm, UiTone::Default),
            nodes::badge(format!("{}", items.len()), UiTone::Muted),
        ],
    );
    let grid = UiNode::Grid {
        columns: 2,
        gap: 12,
        children: items.iter().map(|bundle| bundle_card(bundle)).collect(),
    };
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(10),
            ..NodeStyle::default()
        },
        vec![header, grid],
    )
}

fn bundle_card(bundle: &CatalogBundleView) -> UiNode {
    let summary = if bundle.summary.trim().is_empty() {
        bundle.id.clone()
    } else {
        bundle.summary.clone()
    };
    let foot = nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            gap: Some(8),
            height: Some(30),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            ..NodeStyle::default()
        },
        vec![
            nodes::text(bundle_meta_label(bundle), TextSize::Xs, UiTone::Muted),
            bundle_action(bundle),
        ],
    );
    nodes::boxed(
        NodeStyle {
            axis: Axis::Vertical,
            gap: Some(11),
            padding_x: Some(15),
            padding_y: Some(14),
            radius: Some(14),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            full_height: true,
            colors: Some(NodeColors {
                bg: None,
                border: Some("#818cf855".to_owned()),
                hover_bg: Some("#6366f114".to_owned()),
                hover_border: Some("#a5b4fc".to_owned()),
                text: None,
                hover_text: None,
            }),
            ..NodeStyle::default()
        },
        vec![
            bundle_card_head(bundle),
            nodes::text(summary, TextSize::Xs, UiTone::Muted),
            UiNode::RichText {
                value: format_members(&bundle.plugins),
                size: TextSize::Xs,
                tone: UiTone::Muted,
                bold: false,
                mono: true,
                color: None,
                size_px: Some(11),
                weight: None,
            },
            UiNode::Spacer,
            foot,
        ],
    )
}

fn bundle_card_head(bundle: &CatalogBundleView) -> UiNode {
    let byline = if !bundle.repo_owner.trim().is_empty() {
        format!("by {} · {}", bundle.repo_owner.trim(), bundle.repo_name)
    } else {
        bundle.repo_name.clone()
    };
    let count_pill = format!("{} plugins", bundle.plugins.len());
    nodes::boxed(
        NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            gap: Some(11),
            ..NodeStyle::default()
        },
        vec![
            colored_icon_tile("layers", "#6366f126", "#818cf855", "#a5b4fc", 40),
            nodes::boxed(
                NodeStyle {
                    axis: Axis::Vertical,
                    gap: Some(2),
                    flex_grow: Some(1),
                    ..NodeStyle::default()
                },
                vec![
                    nodes::bold(&bundle.name, TextSize::Sm, UiTone::Default),
                    nodes::text(byline, TextSize::Xs, UiTone::Muted),
                ],
            ),
            color_pill(&count_pill, "#6366f126", "#818cf855", "#a5b4fc"),
        ],
    )
}

fn format_members(plugins: &[String]) -> String {
    if plugins.is_empty() {
        return "Includes: none".to_owned();
    }
    const MAX_SHOWN: usize = 3;
    if plugins.len() <= MAX_SHOWN {
        return format!("Includes: {}", plugins.join(", "));
    }
    let head = plugins[..MAX_SHOWN].join(", ");
    format!("Includes: {head} +{} more", plugins.len() - MAX_SHOWN)
}

fn bundle_meta_label(bundle: &CatalogBundleView) -> String {
    let base = if bundle.total_size_bytes > 0 {
        format!(
            "v{} · {} KB",
            bundle.version,
            bundle.total_size_bytes.div_ceil(1024)
        )
    } else {
        format!("v{}", bundle.version)
    };
    if bundle.installed_count > 0 && bundle.installed_count < bundle.plugins.len() {
        format!(
            "{base} · {}/{} installed",
            bundle.installed_count,
            bundle.plugins.len()
        )
    } else {
        base
    }
}

fn bundle_action(bundle: &CatalogBundleView) -> UiNode {
    let install_payload = json!({ "bundle_id": &bundle.id, "repo_id": &bundle.repo_id });
    let remove_payload = json!({ "bundle_id": &bundle.id });
    match bundle.status.as_str() {
        "incompatible" => nodes::badge("Incompatible", UiTone::Warning),
        "update_available" => {
            let mut controls = vec![
                Action::new(
                    &format!("repo-bundle-update-{}", bundle.id),
                    SERVICE,
                    "install_repo_bundle",
                )
                .icon("download")
                .label(&format!("Update v{}", bundle.version))
                .variant(ButtonVariant::Primary)
                .payload(install_payload)
                .build(),
            ];
            if bundle.installed_version.is_some() {
                controls.push(remove_bundle_button(&bundle.id, remove_payload));
            }
            nodes::row(6, controls)
        }
        "installed" => {
            let mut controls = vec![
                nodes::badge("Installed", UiTone::Success),
                Action::new(
                    &format!("repo-bundle-reinstall-{}", bundle.id),
                    SERVICE,
                    "install_repo_bundle",
                )
                .icon("refresh-cw")
                .tooltip("Reinstall bundle from repo")
                .variant(ButtonVariant::Icon)
                .payload(install_payload)
                .build(),
            ];
            if bundle.installed_version.is_some() {
                controls.push(remove_bundle_button(&bundle.id, remove_payload));
            }
            nodes::row(6, controls)
        }
        _ => Action::new(
            &format!("repo-bundle-install-{}", bundle.id),
            SERVICE,
            "install_repo_bundle",
        )
        .icon("download")
        .label("Install bundle")
        .variant(ButtonVariant::Primary)
        .payload(install_payload)
        .build(),
    }
}

fn remove_bundle_button(bundle_id: &str, payload: serde_json::Value) -> UiNode {
    Action::new(
        &format!("repo-bundle-remove-{bundle_id}"),
        SERVICE,
        "remove_repo_bundle",
    )
    .icon("trash")
    .tooltip("Remove bundle plugins")
    .variant(ButtonVariant::Icon)
    .payload(payload)
    .build()
}

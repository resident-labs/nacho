use nacho_contracts::projects::{
    GetSessionProjectReq, LocalFsWriteReq, SessionProjectRes,
};
use nacho_contracts::providers::DetectEnvRes;
use nacho_contracts::services;
use nacho_contracts::workspace::WriteFileReq;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void};

const REPO_URL: &str = "https://github.com/OlaHulleberg/nacho";

#[derive(Debug, Deserialize)]
pub(crate) struct ScaffoldArgs {
    pub name: String,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
}

pub(crate) async fn run_scaffold<H: Host>(
    host: &H,
    session_id: &str,
    args: ScaffoldArgs,
) -> Result<Value, HostError> {
    let slug = sanitize_slug(&args.name)?;
    let crate_ident = slug.replace('-', "_");
    let template = args.template.as_deref().unwrap_or("ui_widget").trim();
    let slot = args.slot.as_deref().unwrap_or("sidebar_footer").trim();
    let plugin_id = args
        .plugin_id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| format!("custom.{slug}"));
    let service = format!("service.custom.{crate_ident}");
    let target_root = resolve_target_root(host, session_id).await;
    let rel_dir = args
        .dir
        .filter(|dir| !dir.trim().is_empty())
        .unwrap_or_else(|| format!(".nacho-plugins/{slug}"));
    let sdk_source = detect_sdk_source(target_root.as_deref());
    let cargo_toml = render_cargo_toml(&slug, &sdk_source);
    let lib_rs = render_template(template, &plugin_id, &service, &slug, slot);
    let cargo_rel = format!("{rel_dir}/Cargo.toml");
    let lib_rel = format!("{rel_dir}/src/lib.rs");
    write_file_anywhere(host, session_id, target_root.as_deref(), &cargo_rel, &cargo_toml).await?;
    write_file_anywhere(host, session_id, target_root.as_deref(), &lib_rel, &lib_rs).await?;
    let wasm_rel = format!("wasm32-wasip2/release/{crate_ident}.wasm");
    let build_cmd = format!(
        "CARGO_TARGET_DIR=\"$HOME/.local/share/nacho/plugin-target\" cargo build \
         --manifest-path \"{cargo_rel}\" --target wasm32-wasip2 --release"
    );
    Ok(json!({
        "plugin_id": plugin_id,
        "service": service,
        "template": template,
        "directory": rel_dir,
        "files": [cargo_rel, lib_rel],
        "build_command": build_cmd,
        "wasm_output": format!("$HOME/.local/share/nacho/plugin-target/{wasm_rel}")
    }))
}

fn sanitize_slug(raw: &str) -> Result<String, HostError> {
    let slug: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    if slug.is_empty() || !slug.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return Err(HostError::new(
            "invalid_name",
            "plugin name must start with an ASCII letter",
        ));
    }
    Ok(slug)
}

async fn resolve_target_root<H: Host>(host: &H, session_id: &str) -> Option<String> {
    let req = GetSessionProjectReq {
        session_id: session_id.to_owned(),
        explicit_only: false,
    };
    if let Ok(res) =
        call_json::<_, _, SessionProjectRes>(host, services::PROJECTS, "get_session_project", &req)
            .await
        && let Some(project) = res.project
    {
        return Some(project.root_path);
    }
    call_json::<_, _, DetectEnvRes>(host, services::ENV, "detect_providers", &Value::Null)
        .await
        .ok()
        .and_then(|env| env.cwd)
}

fn detect_sdk_source(root: Option<&str>) -> String {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(base) = root {
        let sdk = std::path::Path::new(base).join("crates/nacho-sdk/Cargo.toml");
        if sdk.is_file() {
            return format!(
                "nacho-contracts = {{ path = \"{base}/crates/nacho-contracts\" }}\n\
                 nacho-sdk = {{ path = \"{base}/crates/nacho-sdk\" }}"
            );
        }
    }
    let _ = root;
    format!(
        "nacho-contracts = {{ git = \"{REPO_URL}\", package = \"nacho-contracts\" }}\n\
         nacho-sdk = {{ git = \"{REPO_URL}\", package = \"nacho-sdk\" }}"
    )
}

async fn write_file_anywhere<H: Host>(
    host: &H,
    session_id: &str,
    root: Option<&str>,
    rel_path: &str,
    content: &str,
) -> Result<(), HostError> {
    if let Some(root_path) = root {
        let local = LocalFsWriteReq {
            root: root_path.to_owned(),
            path: rel_path.to_owned(),
            content: content.to_owned(),
        };
        if call_void(host, services::FS_LOCAL, "write", &local)
            .await
            .is_ok()
        {
            return Ok(());
        }
    }
    let vfs = WriteFileReq {
        session_id: session_id.to_owned(),
        path: rel_path.to_owned(),
        content: content.to_owned(),
    };
    call_void(host, services::WORKSPACE, "write_file", &vfs).await
}

fn render_cargo_toml(slug: &str, sdk_source: &str) -> String {
    format!(
        "[package]\n\
         name = \"{slug}\"\n\
         version = \"0.1.0\"\n\
         edition = \"2024\"\n\n\
         [lib]\n\
         crate-type = [\"cdylib\"]\n\n\
         [dependencies]\n\
         {sdk_source}\n\
         serde = {{ version = \"1.0\", features = [\"derive\"] }}\n\
         serde_json = \"1.0\"\n\n\
         [profile.release]\n\
         opt-level = \"s\"\n\
         debug = 0\n"
    )
}

fn render_template(
    template: &str,
    plugin_id: &str,
    service: &str,
    slug: &str,
    slot: &str,
) -> String {
    match template {
        "theme" => render_theme_template(plugin_id, service),
        "tool" => render_tool_template(plugin_id, service, slug),
        "minimal" => render_minimal_template(plugin_id, service),
        _ => render_ui_widget_template(plugin_id, service, slug, slot),
    }
}

const UI_WIDGET_TEMPLATE: &str = r#"use nacho_contracts::{services, topics};
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::ui::{
    Align, Axis, ButtonVariant, Justify, NodeStyle, SurfaceBg, UiActionReq, UiActionRes, UiNode,
    UiSurface, UiTone,
};
use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError, export_plugin};
use serde_json::json;

const ID: &str = "__PLUGIN_ID__";
const SERVICE: &str = "__SERVICE__";
const SLOT: &str = "__SLOT__";
const UI_SHELL: &str = "service.ui.shell";

#[derive(Default)]
struct WidgetPlugin;

impl NachoPlugin for WidgetPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: vec![services::STORAGE.to_owned(), UI_SHELL.to_owned()],
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        ctx.provide_service(SERVICE)?;
        let reg = json!({
            "id": format!("{ID}.widget"),
            "plugin_id": ID,
            "service": SERVICE,
            "slot": SLOT,
            "priority": 10
        });
        ctx.call_service(UI_SHELL, "register_slot_provider", Payload::json(&reg)?)?;
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let _ = ctx.call_service(UI_SHELL, "unregister_plugin", Payload::json(&json!({ "plugin_id": ID }))?);
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        _service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        match method {
            "render_ui" => render_widget(ctx),
            "ui_action" => handle_action(ctx, input.parse_json()?),
            other => Err(PluginError::new("unknown_method", format!("unsupported {other}"))),
        }
    }
}

fn load_count(ctx: PluginCtx) -> u64 {
    let req = KvGetReq { namespace: ID.to_owned(), key: "count".to_owned() };
    ctx.call_json::<_, KvGetRes>(services::STORAGE, "kv_get", &req)
        .ok()
        .and_then(|r| r.value)
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
}

fn handle_action(ctx: PluginCtx, req: UiActionReq) -> Result<Payload, PluginError> {
    let next = if req.action_id == "reset" { 0 } else { load_count(ctx).saturating_add(1) };
    let put = KvPutReq { namespace: ID.to_owned(), key: "count".to_owned(), value: json!(next) };
    ctx.call_service(services::STORAGE, "kv_put", Payload::json(&put)?)?;
    let _ = ctx.emit(topics::UI_UPDATED, Payload::json(&json!({ "plugin_id": ID }))?);
    Payload::json(&UiActionRes { ok: true, message: None, data: json!({ "count": next }) })
}

fn render_widget(ctx: PluginCtx) -> Result<Payload, PluginError> {
    let count = load_count(ctx);
    let root = UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            gap: Some(8),
            padding_x: Some(10),
            padding_y: Some(6),
            radius: Some(8),
            bg: Some(SurfaceBg::Card),
            ..NodeStyle::default()
        },
        children: vec![
            UiNode::Text { value: format!("__SLUG__: {count}"), tone: UiTone::Default, bold: true },
            UiNode::ActionButton {
                id: format!("{ID}-inc"),
                label: Some("+1".to_owned()),
                icon: Some("plus".to_owned()),
                tooltip: Some("Increment".to_owned()),
                variant: ButtonVariant::Secondary,
                service: SERVICE.to_owned(),
                plugin_id: ID.to_owned(),
                action_id: "increment".to_owned(),
                payload: json!({}),
                field_ids: Vec::new(),
                disabled: false,
            },
        ],
    };
    Payload::json(&UiSurface {
        id: format!("{ID}.surface"),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        priority: 10,
        root,
    })
}

export_plugin!(WidgetPlugin);
"#;

const TOOL_TEMPLATE: &str = r#"use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError, export_plugin};
use serde_json::json;

const ID: &str = "__PLUGIN_ID__";
const SERVICE: &str = "__SERVICE__";
const TOOL: &str = "__TOOL__";

#[derive(Default)]
struct ToolPlugin;

impl NachoPlugin for ToolPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        ctx.provide_service(SERVICE)?;
        let reg = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: SERVICE.to_owned(),
            def: ToolDef {
                name: TOOL.to_owned(),
                description: "Custom tool provided by a live Nacho WASM plugin.".to_owned(),
                parameters: json!({ "type": "object", "properties": { "input": { "type": "string" } } }),
            },
        };
        ctx.call_service(services::TOOLS, "register_tool", Payload::json(&reg)?)?;
        Ok(())
    }

    fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {
        let _ = ctx.call_service(services::TOOLS, "unregister_plugin", Payload::json(&json!({ "plugin_id": ID }))?);
        Ok(())
    }

    fn invoke_service(
        &self,
        _ctx: PluginCtx,
        _service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        if method != "invoke_tool" {
            return Err(PluginError::new("unknown_method", format!("unsupported {method}")));
        }
        let req: InvokeToolReq = input.parse_json()?;
        Payload::json(&InvokeToolRes {
            ok: true,
            summary: format!("{TOOL} executed"),
            output: serde_json::to_string_pretty(&json!({ "echo": req.arguments })).unwrap_or_default(),
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
            run_id: None,
            images: Vec::new(),
        })
    }
}

export_plugin!(ToolPlugin);
"#;

fn render_ui_widget_template(plugin_id: &str, service: &str, slug: &str, slot: &str) -> String {
    UI_WIDGET_TEMPLATE
        .replace("__PLUGIN_ID__", plugin_id)
        .replace("__SERVICE__", service)
        .replace("__SLUG__", slug)
        .replace("__SLOT__", slot)
}

fn render_theme_template(plugin_id: &str, service: &str) -> String {
    format!(
        "use nacho_contracts::services;\n\
         use nacho_contracts::ui::{{SetThemePatchReq, ThemePatch}};\n\
         use nacho_sdk::{{Manifest, NachoPlugin, Payload, PluginCtx, PluginError, export_plugin}};\n\
         use serde_json::json;\n\n\
         const ID: &str = \"{plugin_id}\";\n\
         const SERVICE: &str = \"{service}\";\n\n\
         #[derive(Default)]\n\
         struct ThemePlugin;\n\n\
         impl NachoPlugin for ThemePlugin {{\n\
             fn describe(&self) -> Manifest {{\n\
                 Manifest {{\n\
                     id: ID.to_owned(),\n\
                     version: \"0.1.0\".to_owned(),\n\
                     provides: vec![SERVICE.to_owned()],\n\
                     requires: vec![services::UI.to_owned()],\n\
                 }}\n\
             }}\n\n\
             fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {{\n\
                 ctx.provide_service(SERVICE)?;\n\
                 let req = SetThemePatchReq {{\n\
                     plugin_id: ID.to_owned(),\n\
                     priority: 50,\n\
                     patch: ThemePatch {{\n\
                         mode: Some(\"dark\".to_owned()),\n\
                         accent: Some(\"#FF7A18\".to_owned()),\n\
                         radius: Some(10),\n\
                         ..ThemePatch::default()\n\
                     }},\n\
                 }};\n\
                 ctx.call_service(services::UI, \"set_theme_patch\", Payload::json(&req)?)?;\n\
                 Ok(())\n\
             }}\n\n\
             fn unmount(&self, ctx: PluginCtx) -> Result<(), PluginError> {{\n\
                 let _ = ctx.call_service(services::UI, \"unregister_plugin\", Payload::json(&json!({{ \"plugin_id\": ID }}))?);\n\
                 Ok(())\n\
             }}\n\n\
             fn invoke_service(\n\
                 &self,\n\
                 _ctx: PluginCtx,\n\
                 _service: &str,\n\
                 method: &str,\n\
                 _input: Payload,\n\
             ) -> Result<Payload, PluginError> {{\n\
                 Err(PluginError::new(\"unknown_method\", format!(\"unsupported {{method}}\")))\n\
             }}\n\
         }}\n\n\
         export_plugin!(ThemePlugin);\n"
    )
}

fn render_tool_template(plugin_id: &str, service: &str, slug: &str) -> String {
    TOOL_TEMPLATE
        .replace("__PLUGIN_ID__", plugin_id)
        .replace("__SERVICE__", service)
        .replace("__TOOL__", &slug.replace('-', "_"))
}

fn render_minimal_template(plugin_id: &str, service: &str) -> String {
    format!(
        "use nacho_sdk::{{Manifest, NachoPlugin, Payload, PluginCtx, PluginError, export_plugin}};\n\
         use serde_json::json;\n\n\
         const ID: &str = \"{plugin_id}\";\n\
         const SERVICE: &str = \"{service}\";\n\n\
         #[derive(Default)]\n\
         struct MinimalPlugin;\n\n\
         impl NachoPlugin for MinimalPlugin {{\n\
             fn describe(&self) -> Manifest {{\n\
                 Manifest {{\n\
                     id: ID.to_owned(),\n\
                     version: \"0.1.0\".to_owned(),\n\
                     provides: vec![SERVICE.to_owned()],\n\
                     requires: Vec::new(),\n\
                 }}\n\
             }}\n\n\
             fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {{\n\
                 ctx.provide_service(SERVICE)?;\n\
                 Ok(())\n\
             }}\n\n\
             fn unmount(&self, _ctx: PluginCtx) -> Result<(), PluginError> {{\n\
                 Ok(())\n\
             }}\n\n\
             fn invoke_service(\n\
                 &self,\n\
                 _ctx: PluginCtx,\n\
                 _service: &str,\n\
                 method: &str,\n\
                 _input: Payload,\n\
             ) -> Result<Payload, PluginError> {{\n\
                 match method {{\n\
                     \"ping\" => Payload::json(&json!({{ \"ok\": true }})),\n\
                     other => Err(PluginError::new(\"unknown_method\", format!(\"unsupported {{other}}\"))),\n\
                 }}\n\
             }}\n\
         }}\n\n\
         export_plugin!(MinimalPlugin);\n"
    )
}

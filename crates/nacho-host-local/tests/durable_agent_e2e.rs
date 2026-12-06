use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nacho_contracts::agent::{LoopPhase, ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::services;
use nacho_contracts::session::{
    CreateSessionReq, ForkSessionReq, GetEventsReq, GetEventsRes, SessionMeta,
};
use nacho_contracts::workspace::{ReadFileReq, ReadFileRes};
use nacho_host_local::{
    KernelControlPlugin, LocalHttpPlugin, LocalWasmExecPlugin, SqliteStoragePlugin, WasmtimeLoader,
};
use nacho_kernel::{Kernel, Payload, PluginState};

struct Phase2Plugins {
    session_log: Vec<u8>,
    llm: Vec<u8>,
    codemode: Vec<u8>,
    compute_registry: Vec<u8>,
    compute_local: Vec<u8>,
    tools_core: Vec<u8>,
    durable_loop: Vec<u8>,
}

fn repo_root() -> Result<PathBuf, Box<dyn Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot resolve repo root".into())
}

fn build_wasip2(plugin_dir: &str, artifact_name: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    let root = repo_root()?;
    let manifest = root.join("plugins").join(plugin_dir).join("Cargo.toml");
    let target_dir = root.join("target").join("wasm-phase2-builds");

    let output = Command::new("cargo")
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target")
        .arg("wasm32-wasip2")
        .arg("--target-dir")
        .arg(&target_dir)
        .output()?;

    if !output.status.success() {
        return Err(format!(
            "failed to build {plugin_dir}:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let wasm_path = target_dir
        .join("wasm32-wasip2")
        .join("debug")
        .join(format!("{artifact_name}.wasm"));
    Ok(std::fs::read(&wasm_path)?)
}

fn build_all_plugins() -> Result<Phase2Plugins, Box<dyn Error>> {
    Ok(Phase2Plugins {
        session_log: build_wasip2("session-log", "session_log")?,
        llm: build_wasip2("llm", "llm")?,
        codemode: build_wasip2("codemode", "nacho_codemode")?,
        compute_registry: build_wasip2("compute-registry", "nacho_compute_registry")?,
        compute_local: build_wasip2("compute-local", "nacho_compute_local")?,
        tools_core: build_wasip2("tools-core", "nacho_tools_core")?,
        durable_loop: build_wasip2("durable-loop", "nacho_durable_loop")?,
    })
}

async fn boot_kernel_with_db(
    db_path: &Path,
    plugins: &Phase2Plugins,
) -> Result<Kernel, Box<dyn Error>> {
    let loader = Arc::new(WasmtimeLoader::new(tokio::runtime::Handle::current())?);
    let kernel = Kernel::with_loader(loader);

    kernel
        .load_bytes(&plugins.codemode, Payload::empty())
        .await?;
    kernel
        .load_bytes(&plugins.durable_loop, Payload::empty())
        .await?;
    kernel
        .load_bytes(&plugins.tools_core, Payload::empty())
        .await?;
    kernel
        .load_bytes(&plugins.compute_registry, Payload::empty())
        .await?;
    kernel
        .load_bytes(&plugins.compute_local, Payload::empty())
        .await?;
    kernel.load_bytes(&plugins.llm, Payload::empty()).await?;
    kernel
        .load_bytes(&plugins.session_log, Payload::empty())
        .await?;

    let pre = kernel.status();
    assert!(pre.active_services.is_empty());

    kernel
        .register_plugin(
            Arc::new(KernelControlPlugin::new(kernel.clone())),
            Payload::empty(),
        )
        .await?;
    kernel
        .register_plugin(Arc::new(LocalHttpPlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(LocalWasmExecPlugin::new()), Payload::empty())
        .await?;
    let storage = SqliteStoragePlugin::open(db_path)?;
    kernel
        .register_plugin(Arc::new(storage), Payload::empty())
        .await?;

    let post = kernel.status();
    assert!(post.plugins.iter().all(|p| p.state == PluginState::Active));
    Ok(kernel)
}

fn mock_model() -> ModelConfig {
    ModelConfig {
        provider: "mock".into(),
        model: "mock-v1".into(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
        account_id: None,
    }
}

async fn call_json<Req: serde::Serialize, Res: serde::de::DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    req: &Req,
) -> Result<Res, Box<dyn Error>> {
    let out = kernel
        .call_service(service, method, Payload::json(req)?)
        .await?;
    Ok(out.parse_json()?)
}

async fn verify_workspace_and_fork(kernel: &Kernel) -> Result<(), Box<dyn Error>> {
    let file: ReadFileRes = call_json(
        kernel,
        services::WORKSPACE,
        "read_file",
        &ReadFileReq {
            session_id: "s1".into(),
            path: "hello.txt".into(),
        },
    )
    .await?;
    assert_eq!(file.content.as_deref(), Some("Hello from Nacho!"));

    let forked: SessionMeta = call_json(
        kernel,
        services::SESSION,
        "fork_session",
        &ForkSessionReq {
            source_session_id: "s1".into(),
            new_session_id: "s1-fork".into(),
            title: "Forked".into(),
            up_to_seq: Some(2),
        },
    )
    .await?;
    assert_eq!(forked.parent_session_id.as_deref(), Some("s1"));

    let events: GetEventsRes = call_json(
        kernel,
        services::SESSION,
        "get_events",
        &GetEventsReq {
            session_id: "s1-fork".into(),
            after_seq: 0,
            limit: None,
        },
    )
    .await?;
    assert_eq!(events.events.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_loop_survives_full_kernel_restart_and_hot_swap() -> Result<(), Box<dyn Error>> {
    let plugins = build_all_plugins()?;
    let db_path = std::env::temp_dir().join(format!("nacho_e2e_{}.sqlite", std::process::id()));
    let _ = std::fs::remove_file(&db_path);

    let kernel_a = boot_kernel_with_db(&db_path, &plugins).await?;
    let _: SessionMeta = call_json(
        &kernel_a,
        services::SESSION,
        "create_session",
        &CreateSessionReq {
            id: "s1".into(),
            title: "Crash Recovery".into(),
        },
    )
    .await?;

    let paused: TurnRes = call_json(
        &kernel_a,
        services::LOOP,
        "run_turn",
        &RunTurnReq {
            session_id: "s1".into(),
            prompt: "Create hello.txt".into(),
            images: Vec::new(),
            attachments: Vec::new(),
            model_config: mock_model(),
            max_steps: 8,
            step_budget: Some(1),
            supports_vision: None,
            context_window: None,
            expected_runtime_id: None,
        },
    )
    .await?;
    assert!(matches!(paused.phase, LoopPhase::PendingExec { .. }));

    drop(kernel_a);

    let kernel_b = boot_kernel_with_db(&db_path, &plugins).await?;
    let completed: TurnRes = call_json(
        &kernel_b,
        services::LOOP,
        "resume",
        &ResumeReq {
            session_id: "s1".into(),
            step_budget: None,
            expected_runtime_id: None,
        },
    )
    .await?;
    assert!(matches!(completed.phase, LoopPhase::Completed { .. }));

    kernel_b
        .reload_bytes("nacho.durable-loop", &plugins.durable_loop, None)
        .await?;
    verify_workspace_and_fork(&kernel_b).await?;

    let _ = std::fs::remove_file(&db_path);
    Ok(())
}

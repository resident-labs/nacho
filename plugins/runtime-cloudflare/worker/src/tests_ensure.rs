#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nacho_compute_registry::ComputeRegistryNativePlugin;
use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeProvider, ComputeState,
    ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
};
use nacho_contracts::exec::{
    CodeModeRunReq, CodeModeRunRes, ExecBackendHint, ExecRequest, ExecResult, RepoHydration,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{ReadFileReq, ReadFileRes, WriteFileReq};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use nacho_tools_core::ToolsCoreNativePlugin;
use serde_json::{Value, json};

use crate::compute_ops::{
    CF_COMPUTE_SERVICE, CF_PROVIDER_ID, ClearAdmission, EnsureHealth, HealthIdentity,
    PROMOTION_STALE_MS, RESETTING_STALE_MS, WorkspaceOwner, admit_workspace_route,
    admit_workspace_route_kernel, begin_workspace_clear, dispatch_compute_sleep,
    dispatch_session_sleep, ensure_container_awake, ensure_session, finish_workspace_clear,
    invoke_tool, is_session_promoted, now_ms, parse_deployment_kind, parse_ensure_health,
    parse_health_identity, parse_workspace_owner, plugin_error_status, provider_capabilities,
    provider_container_capabilities, provider_tier, requires_container_wake, reset_completed,
    resolve_ensure_owner, rollback_workspace_clear_on_busy, set_workspace_owner,
    should_hydrate_on_ensure, sync_workspace_payload, unpin_session, wait_for_clear_completion,
    wait_for_promotion_settle, workspace_owner_kernel, workspace_reset_err,
};
use crate::shell::ShellRunOutcome;
use crate::workspace_router::{CfSandboxPlugin, SandboxBackend};

fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

fn id(generation: &str, workspace_id: &str) -> HealthIdentity {
    HealthIdentity {
        generation: generation.to_owned(),
        workspace_id: workspace_id.to_owned(),
    }
}

#[test]
fn parse_deployment_kind_requires_positive_typed_evidence() {
    assert_eq!(
        parse_deployment_kind(r#"{"deployment":"container","state":"sleeping"}"#),
        Some("container")
    );
    assert_eq!(
        parse_deployment_kind(r#"{"deployment":"isolate_only","state":"isolate_only"}"#),
        Some("isolate_only")
    );
    assert_eq!(parse_deployment_kind(r#"{"state":"sleeping"}"#), None);
    assert_eq!(parse_deployment_kind(r#"{"deployment":"unknown"}"#), None);
    assert_eq!(parse_deployment_kind("not-json"), None);
}

#[test]
fn parse_health_identity_requires_both_generation_and_workspace_id() {
    let parsed = parse_health_identity(
        r#"{"ok":true,"generation":" boot-gen-42 ","workspace_id":" ws-42 "}"#,
    )
    .unwrap();
    assert_eq!(parsed, id("boot-gen-42", "ws-42"));
    assert!(parse_health_identity(r#"{"ok":true,"generation":"boot-gen-42"}"#).is_err());
    assert!(parse_health_identity(r#"{"ok":true,"workspace_id":"ws-42"}"#).is_err());
    assert!(
        parse_health_identity(r#"{"ok":true,"generation":"  ","workspace_id":"ws-42"}"#).is_err()
    );
    assert!(
        parse_health_identity(r#"{"ok":true,"generation":"boot-gen-42","workspace_id":"  "}"#)
            .is_err()
    );
    assert!(parse_health_identity("not-json").is_err());
}

#[test]
fn provider_capabilities_and_tier_gate_exec_stream_on_container_binding() {
    assert_eq!(provider_tier(false), ComputeTier::Isolate);
    assert_eq!(provider_tier(true), ComputeTier::Container);

    let isolate_caps = provider_capabilities(false);
    assert!(isolate_caps.contains(&ComputeCapability::WorkspaceFiles));
    assert!(!isolate_caps.contains(&ComputeCapability::ExecStream));
    assert!(!isolate_caps.contains(&ComputeCapability::Sleep));

    let container_caps = provider_capabilities(true);
    assert!(container_caps.contains(&ComputeCapability::WorkspaceFiles));
    assert!(container_caps.contains(&ComputeCapability::ExecStream));
    assert!(container_caps.contains(&ComputeCapability::Sleep));
}

#[test]
fn isolate_ensure_never_wakes_container_on_either_deployment() {
    run(async {
        let wakes = AtomicUsize::new(0);
        let isolate_requests = vec![
            ComputeEnsureReq {
                session_id: "sess-1".to_owned(),
                min_tier: None,
                required_capabilities: vec![ComputeCapability::WorkspaceFiles],
            },
            ComputeEnsureReq {
                session_id: "sess-1".to_owned(),
                min_tier: Some(ComputeTier::Isolate),
                required_capabilities: vec![ComputeCapability::Shell],
            },
            ComputeEnsureReq {
                session_id: "sess-1".to_owned(),
                min_tier: None,
                required_capabilities: vec![ComputeCapability::CodeExec],
            },
        ];

        for req in isolate_requests {
            assert!(!requires_container_wake(&req));
            for has_container in [true, false] {
                let res = ensure_session(req.clone(), has_container, |_sid| async {
                    wakes.fetch_add(1, Ordering::SeqCst);
                    Ok(id("unexpected-wake", "ws-unexpected"))
                })
                .await
                .unwrap();
                assert_eq!(res.tier, ComputeTier::Isolate);
                assert!(res.generation.is_none());
                assert!(res.workspace_id.is_none());
                assert!(!res.capabilities.contains(&ComputeCapability::ExecStream));
            }
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn container_ensure_hydrates_once_and_second_ensure_preserves_container_edits() {
    run(async {
        let vfs = BTreeMap::from([("prep.txt".to_owned(), "from-vfs".to_owned())]);
        let container_files = Mutex::new(BTreeMap::<String, String>::new());
        let hydrated_gen = Mutex::new(Option::<String>::None);
        let hydrate_calls = AtomicUsize::new(0);

        let run_ensure = || {
            let req = ComputeEnsureReq {
                session_id: "sess-2".to_owned(),
                min_tier: Some(ComputeTier::Container),
                required_capabilities: vec![ComputeCapability::ExecStream],
            };
            let vfs_ref = &vfs;
            let files_ref = &container_files;
            let hyd_ref = &hydrated_gen;
            let calls_ref = &hydrate_calls;
            async move {
                ensure_session(req, true, |_sid| async move {
                    let current_hyd = hyd_ref.lock().unwrap().clone();
                    let state = if current_hyd.is_some() {
                        ComputeState::Awake
                    } else {
                        ComputeState::Sleeping
                    };
                    if should_hydrate_on_ensure(
                        state,
                        current_hyd.is_some(),
                        current_hyd.as_deref(),
                        current_hyd.as_deref(),
                    ) {
                        calls_ref.fetch_add(1, Ordering::SeqCst);
                        *files_ref.lock().unwrap() = vfs_ref.clone();
                        *hyd_ref.lock().unwrap() = Some("boot-gen-1".to_owned());
                    }
                    let health = r#"{"ok":true,"generation":"boot-gen-1","workspace_id":"ws-1"}"#;
                    parse_health_identity(health)
                        .map_err(|err| KernelError::plugin("ensure_failed", err))
                })
                .await
                .unwrap()
            }
        };

        let first = run_ensure().await;
        assert_eq!(first.tier, ComputeTier::Container);
        assert_eq!(first.generation.as_deref(), Some("boot-gen-1"));
        assert_eq!(first.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            container_files.lock().unwrap().get("prep.txt").map(String::as_str),
            Some("from-vfs")
        );

        container_files
            .lock()
            .unwrap()
            .insert("prep.txt".to_owned(), "edited-in-container".to_owned());

        let second = run_ensure().await;
        assert_eq!(second.generation.as_deref(), Some("boot-gen-1"));
        assert_eq!(second.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            container_files.lock().unwrap().get("prep.txt").map(String::as_str),
            Some("edited-in-container")
        );
    });
}

#[test]
fn container_or_stream_ensure_fails_closed_when_binding_missing_or_wake_errors() {
    run(async {
        let stream_req = ComputeEnsureReq {
            session_id: "sess-3".to_owned(),
            min_tier: None,
            required_capabilities: vec![ComputeCapability::ExecStream],
        };
        let err = ensure_session(stream_req.clone(), false, |_sid| async {
            Ok(id("should-not-run", "ws-nope"))
        })
        .await
        .unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "compute_unavailable"));

        let hydration_err = ensure_session(stream_req.clone(), true, |_sid| async {
            Err(KernelError::plugin("hydration_error", "get_hydration failed"))
        })
        .await
        .unwrap_err();
        assert!(
            matches!(hydration_err, KernelError::Plugin { ref code, .. } if code == "hydration_error")
        );

        let empty_ws_err = ensure_session(stream_req, true, |_sid| async {
            Ok(id("boot-gen-1", "   "))
        })
        .await
        .unwrap_err();
        assert!(
            matches!(empty_ws_err, KernelError::Plugin { ref code, .. } if code == "ensure_failed")
        );
    });
}

#[derive(Default)]
struct SharedKvStorage {
    entries: Mutex<BTreeMap<(String, String), Value>>,
    fail_delete: Mutex<bool>,
}

impl PluginInstance for SharedKvStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::STORAGE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match method {
                "kv_get" => {
                    let req: KvGetReq = input.parse_json()?;
                    let val = self
                        .entries
                        .lock()
                        .unwrap()
                        .get(&(req.namespace, req.key))
                        .cloned();
                    Payload::json(&KvGetRes { value: val })
                }
                "kv_put" => {
                    let req: KvPutReq = input.parse_json()?;
                    self.entries
                        .lock()
                        .unwrap()
                        .insert((req.namespace, req.key), req.value);
                    Payload::json(&json!({ "ok": true }))
                }
                "kv_delete" => {
                    if *self.fail_delete.lock().unwrap() {
                        return Err(KernelError::plugin("delete_failed", "disk error"));
                    }
                    let req: KvDeleteReq = input.parse_json()?;
                    self.entries
                        .lock()
                        .unwrap()
                        .remove(&(req.namespace, req.key));
                    Payload::json(&json!({ "ok": true }))
                }
                "kv_list" => {
                    let req: KvListReq = input.parse_json()?;
                    let entries = self
                        .entries
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                        .map(|((_, k), v)| KvEntry {
                            key: k.clone(),
                            value: v.clone(),
                        })
                        .collect();
                    Payload::json(&KvListRes { entries })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct CaptureStorageCtx {
    ctx: Mutex<Option<Context>>,
}

impl PluginInstance for CaptureStorageCtx {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.capture.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: vec![services::STORAGE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            *self.ctx.lock().unwrap() = Some(ctx);
            Ok(())
        })
    }
}

fn boot_ctx_with_storage(storage: Arc<SharedKvStorage>) -> Context {
    let kernel = Kernel::new();
    let cap = Arc::new(CaptureStorageCtx {
        ctx: Mutex::new(None),
    });
    run(kernel.register_plugin(storage, Payload::empty())).unwrap();
    run(kernel.register_plugin(cap.clone(), Payload::empty())).unwrap();
    cap.ctx.lock().unwrap().clone().unwrap()
}

#[test]
fn promotion_flag_persists_across_kernels_and_clears_on_reset() {
    run(async {
        let storage = Arc::new(SharedKvStorage::default());
        let light_ctx = boot_ctx_with_storage(Arc::clone(&storage));
        let full_ctx = boot_ctx_with_storage(Arc::clone(&storage));

        assert!(!is_session_promoted(&light_ctx, "sess-p").await.unwrap());
        assert!(!is_session_promoted(&full_ctx, "sess-p").await.unwrap());

        set_workspace_owner(&light_ctx, "sess-p", WorkspaceOwner::Container { reset_gen: 0 })
            .await
            .unwrap();
        assert!(is_session_promoted(&light_ctx, "sess-p").await.unwrap());
        assert!(is_session_promoted(&full_ctx, "sess-p").await.unwrap());

        let ClearAdmission::Admitted { reset_gen, .. } =
            begin_workspace_clear(&full_ctx, "sess-p").await.unwrap()
        else {
            panic!("expected admitted clear");
        };
        set_workspace_owner(&full_ctx, "sess-p", WorkspaceOwner::Vfs { reset_gen })
            .await
            .unwrap();
        assert!(!is_session_promoted(&light_ctx, "sess-p").await.unwrap());
        assert!(!is_session_promoted(&full_ctx, "sess-p").await.unwrap());
    });
}

#[derive(Clone, Default)]
struct FakeSandboxBackend {
    files: Arc<Mutex<BTreeMap<String, String>>>,
    exec_calls: Arc<Mutex<Vec<ExecRequest>>>,
    promote_calls: Arc<AtomicUsize>,
    file_sizes_calls: Arc<AtomicUsize>,
    snapshot_calls: Arc<AtomicUsize>,
    min_reset_gen: Arc<Mutex<u64>>,
    promote_gate: Arc<Mutex<Option<futures_channel::oneshot::Receiver<()>>>>,
    promote_error_once: Arc<Mutex<Option<String>>>,
    isolate_js_gate: Arc<Mutex<Option<futures_channel::oneshot::Receiver<()>>>>,
    isolate_js_writes: Arc<Mutex<BTreeMap<String, String>>>,
    no_container_binding: Arc<std::sync::atomic::AtomicBool>,
}

impl SandboxBackend for FakeSandboxBackend {
    fn read_file<'a>(
        &'a self,
        _session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, KernelError>> {
        Box::pin(async move { Ok(self.files.lock().unwrap().get(path).cloned()) })
    }

    fn write_file<'a>(
        &'a self,
        _session_id: &'a str,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.files
                .lock()
                .unwrap()
                .insert(path.to_owned(), content.to_owned());
            Ok(())
        })
    }

    fn delete_file<'a>(
        &'a self,
        _session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.files.lock().unwrap().remove(path);
            Ok(())
        })
    }

    fn list_files<'a>(
        &'a self,
        _session_id: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, KernelError>> {
        Box::pin(async move {
            Ok(self
                .files
                .lock()
                .unwrap()
                .keys()
                .filter(|k| prefix.is_empty() || k.starts_with(prefix))
                .cloned()
                .collect())
        })
    }

    fn file_sizes<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, u64>, KernelError>> {
        Box::pin(async move {
            self.file_sizes_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .files
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.len() as u64))
                .collect())
        })
    }

    fn snapshot<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, String>, KernelError>> {
        Box::pin(async move {
            self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.files.lock().unwrap().clone())
        })
    }

    fn promote_checkout<'a>(
        &'a self,
        _session_id: &'a str,
        files: BTreeMap<String, String>,
        _hydration: Option<RepoHydration>,
        reset_gen: u64,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let gate = self.promote_gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            if reset_gen < *self.min_reset_gen.lock().unwrap() {
                return Err(workspace_reset_err());
            }
            self.promote_calls.fetch_add(1, Ordering::SeqCst);
            {
                let mut dst = self.files.lock().unwrap();
                if dst.is_empty() {
                    *dst = files;
                }
            }
            if let Some(code) = self.promote_error_once.lock().unwrap().take() {
                return Err(KernelError::plugin(code, "simulated lost hydrate response"));
            }
            Ok(())
        })
    }

    fn has_container_binding(&self) -> bool {
        !self.no_container_binding.load(Ordering::SeqCst)
    }

    fn is_container_available<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, bool> {
        let available = self.has_container_binding();
        Box::pin(async move { available })
    }

    fn exec_container<'a>(
        &'a self,
        req: &'a ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>> {
        Box::pin(async move {
            self.exec_calls.lock().unwrap().push(req.clone());
            if req.code.contains("checksums.txt") {
                let mut files = self.files.lock().unwrap();
                let prep = files.get("prep.txt").cloned().unwrap_or_default();
                files.insert(
                    "checksums.txt".to_owned(),
                    format!("cksum:{} prep.txt\n", prep.len()),
                );
            }
            Ok(ExecResult {
                stdout: "container-shell-ok".to_owned(),
                stderr: String::new(),
                exit_code: 0,
                file_changes: BTreeMap::from([("shell-out.txt".to_owned(), "from-shell".to_owned())]),
                deleted_files: Vec::new(),
                backend_used: "cf-container".to_owned(),
            })
        })
    }

    fn exec_isolate_js<'a>(
        &'a self,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>> {
        Box::pin(async move {
            self.exec_calls.lock().unwrap().push(req);
            let gate = self.isolate_js_gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            let file_changes = self.isolate_js_writes.lock().unwrap().clone();
            Ok(ExecResult {
                stdout: "isolate-js-ok".to_owned(),
                stderr: String::new(),
                exit_code: 0,
                file_changes,
                deleted_files: Vec::new(),
                backend_used: "cf-isolate".to_owned(),
            })
        })
    }

    fn session_shell_ctx(&self, _session_id: &str) -> (String, BTreeMap<String, String>) {
        (String::new(), BTreeMap::new())
    }

    fn save_session_shell_ctx(
        &self,
        _session_id: &str,
        _requested_cwd: Option<&str>,
        _outcome: &ShellRunOutcome,
    ) {
    }
}

struct FakeCfClearProvider {
    ctx: Mutex<Option<Context>>,
    backend: FakeSandboxBackend,
    clears: AtomicUsize,
    clear_gate: Mutex<Option<futures_channel::oneshot::Receiver<()>>>,
    fail_clear_code: Mutex<Option<String>>,
}

impl PluginInstance for FakeCfClearProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.cf.compute".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![CF_COMPUTE_SERVICE.to_owned()],
            requires: vec![services::STORAGE.to_owned(), services::WORKSPACE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(CF_COMPUTE_SERVICE)?;
            *self.ctx.lock().unwrap() = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method != "clear" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let val: Value = input.parse_json()?;
            let sid = val["session_id"].as_str().unwrap_or_default();
            let ctx = self.ctx.lock().unwrap().clone().unwrap();
            match begin_workspace_clear(&ctx, sid).await? {
                ClearAdmission::Coalesced { reset_gen } => {
                    wait_for_clear_completion(&ctx, sid, reset_gen).await?;
                }
                ClearAdmission::Admitted {
                    reset_gen,
                    since,
                    prior_owner,
                } => {
                    self.clears.fetch_add(1, Ordering::SeqCst);
                    let gate = self.clear_gate.lock().unwrap().take();
                    if let Some(rx) = gate {
                        let _ = rx.await;
                    }
                    let fail_code = self.fail_clear_code.lock().unwrap().take();
                    if let Some(code) = fail_code {
                        if code == "container_busy" {
                            let _ = rollback_workspace_clear_on_busy(
                                &ctx,
                                sid,
                                reset_gen,
                                since,
                                prior_owner,
                            )
                            .await;
                        }
                        return Err(KernelError::plugin(code, "simulated container clear error"));
                    }
                    {
                        let mut min_gen = self.backend.min_reset_gen.lock().unwrap();
                        *min_gen = (*min_gen).max(reset_gen);
                    }
                    self.backend.files.lock().unwrap().clear();
                    if !finish_workspace_clear(&ctx, sid, reset_gen, since).await? {
                        wait_for_clear_completion(&ctx, sid, reset_gen).await?;
                    }
                }
            }
            Payload::json(&Value::Null)
        })
    }
}

fn boot_mounted_sandbox_kernel() -> (
    Kernel,
    Arc<SharedKvStorage>,
    FakeSandboxBackend,
    Arc<FakeCfClearProvider>,
) {
    let storage = Arc::new(SharedKvStorage::default());
    let backend = FakeSandboxBackend::default();
    let cf_clear = Arc::new(FakeCfClearProvider {
        ctx: Mutex::new(None),
        backend: backend.clone(),
        clears: AtomicUsize::new(0),
        clear_gate: Mutex::new(None),
        fail_clear_code: Mutex::new(None),
    });
    let kernel = Kernel::new();
    run(kernel.register_plugin(storage.clone(), Payload::empty())).unwrap();
    run(kernel.register_plugin(
        Arc::new(CfSandboxPlugin::new(backend.clone())),
        Payload::empty(),
    ))
    .unwrap();
    run(kernel.register_plugin(Arc::new(ComputeRegistryNativePlugin::new()), Payload::empty()))
        .unwrap();
    run(kernel.register_plugin(cf_clear.clone(), Payload::empty())).unwrap();
    (kernel, storage, backend, cf_clear)
}

#[test]
fn mounted_router_switches_workspace_and_codemode_to_container_and_unpins_without_pin() {
    run(async {
        let (kernel, storage, backend, cf_clear) = boot_mounted_sandbox_kernel();

        let sid = "sess-mounted";
        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "vfs-v1".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let vfs_keys_before = storage
            .entries
            .lock()
            .unwrap()
            .keys()
            .filter(|(ns, _)| ns != "compute_cf_owner")
            .count();
        assert!(vfs_keys_before >= 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 0 }
        );

        let shell_out: CodeModeRunRes = kernel
            .call_service(
                services::CODEMODE,
                "run",
                Payload::json(&CodeModeRunReq {
                    session_id: sid.to_owned(),
                    code: "echo ok".to_owned(),
                    language: "bash".to_owned(),
                    backend: ExecBackendHint::Container,
                    timeout_ms: None,
                    cwd: None,
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(shell_out.backend_used, "cf-container");
        assert!(backend.exec_calls.lock().unwrap()[0].workspace_files.is_empty());
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );

        let read_seeded: ReadFileRes = kernel
            .call_service(
                services::WORKSPACE,
                "read_file",
                Payload::json(&ReadFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(read_seeded.content.as_deref(), Some("vfs-v1"));

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "after.txt".to_owned(),
                    content: "container-only".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let (synced_base, ignored_base) = sync_workspace_payload(
            &kernel,
            sid,
            &json!({ "files": { "after.txt": "stale-host-sync" }, "baseline": true }),
        )
        .await
        .unwrap();
        assert_eq!(synced_base, 0);
        assert!(ignored_base);

        let js_err = kernel
            .call_service(
                services::CODEMODE,
                "run",
                Payload::json(&CodeModeRunReq {
                    session_id: sid.to_owned(),
                    code: "return 1;".to_owned(),
                    language: "javascript".to_owned(),
                    backend: ExecBackendHint::Auto,
                    timeout_ms: None,
                    cwd: None,
                })
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(js_err, KernelError::Plugin { ref code, .. } if code == "js_unavailable_after_promotion")
        );

        let read_back: ReadFileRes = kernel
            .call_service(
                services::WORKSPACE,
                "read_file",
                Payload::json(&ReadFileReq {
                    session_id: sid.to_owned(),
                    path: "after.txt".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(read_back.content.as_deref(), Some("container-only"));

        let vfs_keys_after = storage
            .entries
            .lock()
            .unwrap()
            .keys()
            .filter(|(ns, _)| ns != "compute_cf_owner")
            .count();
        assert_eq!(vfs_keys_after, vfs_keys_before);

        unpin_session(&kernel, sid).await.unwrap();
        assert_eq!(cf_clear.clears.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );
        assert!(backend.files.lock().unwrap().is_empty());
    });
}

#[test]
fn xargs_external_command_triggers_needs_container_promotes_and_leaves_vfs_untouched() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-xargs";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "hello-vfs\n".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let vfs_snapshot_before: BTreeMap<(String, String), Value> = storage
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, _), _)| ns != "compute_cf_owner")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert!(!vfs_snapshot_before.is_empty());

        let run_res: CodeModeRunRes = kernel
            .call_service(
                services::CODEMODE,
                "run",
                Payload::json(&CodeModeRunReq {
                    session_id: sid.to_owned(),
                    code: "printf 'prep.txt\\n' | xargs cksum > checksums.txt".to_owned(),
                    language: "bash".to_owned(),
                    backend: ExecBackendHint::Auto,
                    timeout_ms: None,
                    cwd: None,
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(run_res.backend_used, "cf-container");
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );

        let read_cksum: ReadFileRes = kernel
            .call_service(
                services::WORKSPACE,
                "read_file",
                Payload::json(&ReadFileReq {
                    session_id: sid.to_owned(),
                    path: "checksums.txt".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(read_cksum.content.as_deref(), Some("cksum:10 prep.txt\n"));

        let vfs_snapshot_after: BTreeMap<(String, String), Value> = storage
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, _), _)| ns != "compute_cf_owner")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(vfs_snapshot_after, vfs_snapshot_before);
    });
}

fn vfs_entries(storage: &SharedKvStorage) -> BTreeMap<(String, String), Value> {
    storage
        .entries
        .lock()
        .unwrap()
        .iter()
        .filter(|((ns, _), _)| ns != "compute_cf_owner")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[test]
fn overlapping_write_file_during_paused_promote_lands_in_container_not_vfs() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-overlap-write";
        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "seed-v1".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let vfs_before = vfs_entries(&storage);

        let (prom_tx, prom_rx) = futures_channel::oneshot::channel();
        *backend.promote_gate.lock().unwrap() = Some(prom_rx);

        let mut promote_fut = Box::pin(kernel.call_service(
            services::WORKSPACE,
            "promote",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(promote_fut.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Promoting { .. }
        ));

        let mut write_fut = Box::pin(kernel.call_service(
            services::WORKSPACE,
            "write_file",
            Payload::json(&WriteFileReq {
                session_id: sid.to_owned(),
                path: "concurrent.txt".to_owned(),
                content: "container-bound".to_owned(),
            })
            .unwrap(),
        ));
        assert!(write_fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(vfs_entries(&storage), vfs_before);

        prom_tx.send(()).unwrap();
        let (prom_res, write_res) = futures_util::future::join(promote_fut, write_fut).await;
        prom_res.unwrap();
        write_res.unwrap();

        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );
        let container_files = backend.files.lock().unwrap().clone();
        assert_eq!(
            container_files.get("prep.txt").map(String::as_str),
            Some("seed-v1")
        );
        assert_eq!(
            container_files.get("concurrent.txt").map(String::as_str),
            Some("container-bound")
        );
        assert_eq!(vfs_entries(&storage), vfs_before);
    });
}

#[test]
fn paused_isolate_run_finishing_after_promoting_commits_nothing_and_returns_retryable_error() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-overlap-isolate";
        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "seed-v1".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let vfs_before = vfs_entries(&storage);

        backend
            .isolate_js_writes
            .lock()
            .unwrap()
            .insert("stale-js.txt".to_owned(), "must-not-land".to_owned());
        let (js_tx, js_rx) = futures_channel::oneshot::channel();
        *backend.isolate_js_gate.lock().unwrap() = Some(js_rx);
        let (prom_tx, prom_rx) = futures_channel::oneshot::channel();
        *backend.promote_gate.lock().unwrap() = Some(prom_rx);

        let mut js_fut = Box::pin(kernel.call_service(
            services::CODEMODE,
            "run",
            Payload::json(&CodeModeRunReq {
                session_id: sid.to_owned(),
                code: "fs.writeFile('stale-js.txt', 'must-not-land')".to_owned(),
                language: "js".to_owned(),
                backend: ExecBackendHint::Auto,
                timeout_ms: None,
                cwd: None,
            })
            .unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(js_fut.as_mut().poll(&mut cx).is_pending());

        let mut promote_fut = Box::pin(kernel.call_service(
            services::WORKSPACE,
            "promote",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        assert!(promote_fut.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Promoting { .. }
        ));

        js_tx.send(()).unwrap();
        let js_err = js_fut.await.unwrap_err();
        assert!(
            matches!(js_err, KernelError::Plugin { ref code, .. } if code == "promotion_in_progress")
        );
        assert_eq!(vfs_entries(&storage), vfs_before);

        prom_tx.send(()).unwrap();
        promote_fut.await.unwrap();
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );
        assert!(!backend.files.lock().unwrap().contains_key("stale-js.txt"));
        assert_eq!(vfs_entries(&storage), vfs_before);
    });
}

#[test]
fn stale_promoting_state_older_than_two_minutes_allows_next_promote_takeover() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-stale-promote";
        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "from-vfs".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let stale_since = now_ms().saturating_sub(PROMOTION_STALE_MS + 5_000);
        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "promoting", "since": stale_since }),
        );

        kernel
            .call_service(
                services::WORKSPACE,
                "promote",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );
        assert_eq!(
            backend.files.lock().unwrap().get("prep.txt").map(String::as_str),
            Some("from-vfs")
        );
    });
}

#[test]
fn js_with_container_backend_fails_before_promotion() {
    run(async {
        let (kernel, _storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-js-container";

        let exec_err = kernel
            .call_service(
                services::EXEC,
                "exec",
                Payload::json(&ExecRequest {
                    session_id: sid.to_owned(),
                    code: "return 1;".to_owned(),
                    language: "js".to_owned(),
                    workspace_files: BTreeMap::new(),
                    backend: ExecBackendHint::Container,
                    timeout_ms: 5_000,
                    cwd: None,
                    hydration: None,
                })
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(exec_err, KernelError::Plugin { ref code, .. } if code == "js_unavailable_after_promotion")
        );

        let cm_err = kernel
            .call_service(
                services::CODEMODE,
                "run",
                Payload::json(&CodeModeRunReq {
                    session_id: sid.to_owned(),
                    code: "return 1;".to_owned(),
                    language: "javascript".to_owned(),
                    backend: ExecBackendHint::Container,
                    timeout_ms: None,
                    cwd: None,
                })
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(cm_err, KernelError::Plugin { ref code, .. } if code == "js_unavailable_after_promotion")
        );
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 0);
        assert!(backend.exec_calls.lock().unwrap().is_empty());
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 0 }
        );
    });
}

#[test]
fn lost_hydrate_response_keeps_vfs_frozen_and_expired_write_file_recovers_to_container() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-lost-hydrate";
        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "seed-v1".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let vfs_before = vfs_entries(&storage);

        *backend.promote_error_once.lock().unwrap() = Some("hydrate_response_lost".to_owned());
        let prom_err = kernel
            .call_service(
                services::WORKSPACE,
                "promote",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(prom_err, KernelError::Plugin { ref code, .. } if code == "hydrate_response_lost")
        );
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Promoting { .. }
        ));

        let blocked_write = kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "after.txt".to_owned(),
                    content: "must-not-write-vfs".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(blocked_write, KernelError::Plugin { ref code, .. } if code == "promotion_in_progress")
        );
        assert_eq!(vfs_entries(&storage), vfs_before);

        let stale_since = now_ms().saturating_sub(PROMOTION_STALE_MS + 5_000);
        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "promoting", "since": stale_since }),
        );

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "after.txt".to_owned(),
                    content: "recovered-in-container".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );
        let container_files = backend.files.lock().unwrap().clone();
        assert_eq!(
            container_files.get("prep.txt").map(String::as_str),
            Some("seed-v1")
        );
        assert_eq!(
            container_files.get("after.txt").map(String::as_str),
            Some("recovered-in-container")
        );
        assert_eq!(vfs_entries(&storage), vfs_before);
    });
}

#[test]
fn stale_promote_attempt_with_mismatched_since_does_not_finalize_newer_takeover() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-mismatched-since";
        let (prom_tx, prom_rx) = futures_channel::oneshot::channel();
        *backend.promote_gate.lock().unwrap() = Some(prom_rx);

        let mut stale_fut = Box::pin(kernel.call_service(
            services::WORKSPACE,
            "promote",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(stale_fut.as_mut().poll(&mut cx).is_pending());
        let WorkspaceOwner::Promoting {
            since: first_since, ..
        } = workspace_owner_kernel(&kernel, sid).await.unwrap()
        else {
            panic!("expected Promoting state");
        };

        let newer_since = first_since.saturating_add(1_000);
        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "promoting", "since": newer_since }),
        );

        prom_tx.send(()).unwrap();
        let err = stale_fut.await.unwrap_err();
        assert!(
            matches!(err, KernelError::Plugin { ref code, .. } if code == "promotion_in_progress")
        );
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Promoting {
                since: newer_since,
                reset_gen: 0,
            }
        );
    });
}

#[test]
fn isolate_ensure_timing_out_on_promoting_returns_promotion_in_progress_not_isolate() {
    run(async {
        let storage = Arc::new(SharedKvStorage::default());
        let ctx = boot_ctx_with_storage(Arc::clone(&storage));
        let sid = "sess-ensure-promoting";
        set_workspace_owner(
            &ctx,
            sid,
            WorkspaceOwner::Promoting {
                since: now_ms(),
                reset_gen: 0,
            },
        )
        .await
        .unwrap();

        let err = resolve_ensure_owner(&ctx, sid, false, || async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            matches!(err, KernelError::Plugin { ref code, .. } if code == "promotion_in_progress")
        );
    });
}

struct FakeAdmissionCfProvider {
    ctx: Mutex<Option<Context>>,
    ensure_calls: Arc<AtomicUsize>,
}

impl PluginInstance for FakeAdmissionCfProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.cf.admission".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![CF_COMPUTE_SERVICE.to_owned()],
            requires: vec![
                services::STORAGE.to_owned(),
                services::COMPUTE.to_owned(),
                services::WORKSPACE.to_owned(),
                services::CODEMODE.to_owned(),
            ],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(CF_COMPUTE_SERVICE)?;
            *self.ctx.lock().unwrap() = Some(ctx.clone());
            let req = RegisterComputeProviderReq {
                provider: ComputeProvider {
                    id: CF_PROVIDER_ID.to_owned(),
                    plugin_id: "test.cf.admission".to_owned(),
                    service: CF_COMPUTE_SERVICE.to_owned(),
                    label: "Cloudflare".to_owned(),
                    description: "Test CF provider".to_owned(),
                    tier: provider_tier(true),
                    priority: 60,
                    admission: ProviderAdmission::Open,
                    capabilities: provider_capabilities(true),
                    container_capabilities: provider_container_capabilities(true),
                    status_detail: None,
                },
            };
            let _ = ctx
                .call_service(services::COMPUTE, "register", Payload::json(&req)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self.ctx.lock().unwrap().clone().unwrap();
            match method {
                "capacity" => Payload::json(&ComputeCapacityRes {
                    admission: ProviderAdmission::Open,
                    available_slots: None,
                    active_sessions: 0,
                }),
                "ensure" => {
                    self.ensure_calls.fetch_add(1, Ordering::SeqCst);
                    let req: ComputeEnsureReq = input.parse_json()?;
                    let res = ensure_session(req, true, |sid| async move {
                        let _ = ctx
                            .call_service(
                                services::WORKSPACE,
                                "promote",
                                Payload::json(&json!({ "session_id": sid }))?,
                            )
                            .await?;
                        Ok(id("gen-1", "ws-1"))
                    })
                    .await?;
                    Payload::json(&res)
                }
                "invoke_tool" => {
                    let req: InvokeToolReq = input.parse_json()?;
                    let res = invoke_tool(&ctx, &req).await?;
                    Payload::json(&res)
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

#[test]
fn code_exec_js_with_container_backend_refused_at_registry_admission_before_promotion() {
    run(async {
        let storage = Arc::new(SharedKvStorage::default());
        let backend = FakeSandboxBackend::default();
        let ensure_calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(FakeAdmissionCfProvider {
            ctx: Mutex::new(None),
            ensure_calls: Arc::clone(&ensure_calls),
        });
        let kernel = Kernel::new();
        kernel
            .register_plugin(storage, Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(
                Arc::new(CfSandboxPlugin::new(backend.clone())),
                Payload::empty(),
            )
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(ComputeRegistryNativePlugin::new()), Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(provider, Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(ToolsCoreNativePlugin::new()), Payload::empty())
            .await
            .unwrap();

        let sid = "sess-tool-admission";
        let container_res: InvokeToolRes = kernel
            .call_service(
                services::TOOLS,
                "invoke",
                Payload::json(&InvokeToolReq {
                    session_id: sid.to_owned(),
                    tool_name: "code_exec".to_owned(),
                    arguments: json!({
                        "code": "return 1;",
                        "language": "js",
                        "backend": "container",
                        "description": "try js in container"
                    }),
                    parent_call_id: None,
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(!container_res.ok);
        assert!(container_res.output.contains("compute_unavailable"));
        assert_eq!(ensure_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 0 }
        );

        let isolate_res: InvokeToolRes = kernel
            .call_service(
                services::TOOLS,
                "invoke",
                Payload::json(&InvokeToolReq {
                    session_id: sid.to_owned(),
                    tool_name: "code_exec".to_owned(),
                    arguments: json!({
                        "code": "return 1;",
                        "language": "js",
                        "backend": "isolate",
                        "description": "run js in isolate"
                    }),
                    parent_call_id: None,
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(isolate_res.output.contains("isolate-js-ok"));
        assert_eq!(ensure_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 0 }
        );

        let bash_res: InvokeToolRes = kernel
            .call_service(
                services::TOOLS,
                "invoke",
                Payload::json(&InvokeToolReq {
                    session_id: sid.to_owned(),
                    tool_name: "code_exec".to_owned(),
                    arguments: json!({
                        "code": "echo ok",
                        "language": "bash",
                        "backend": "container",
                        "description": "run bash in container"
                    }),
                    parent_call_id: None,
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(bash_res.ok);
        assert!(bash_res.output.contains("container-shell-ok"));
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 0 }
        );
    });
}

#[test]
fn isolate_only_backend_refuses_container_promotion_without_freezing_vfs() {
    run(async {
        let (kernel, _storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        backend.no_container_binding.store(true, Ordering::SeqCst);
        let sid = "sess-isolate-only-refuse";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "still-readable".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let err = kernel
            .call_service(
                services::CODEMODE,
                "run",
                Payload::json(&CodeModeRunReq {
                    session_id: sid.to_owned(),
                    code: "echo ok".to_owned(),
                    language: "bash".to_owned(),
                    backend: ExecBackendHint::Container,
                    timeout_ms: None,
                    cwd: None,
                })
                .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, KernelError::Plugin { ref code, .. } if code == "compute_unavailable")
        );
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 0 }
        );

        let read_res: ReadFileRes = kernel
            .call_service(
                services::WORKSPACE,
                "read_file",
                Payload::json(&ReadFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(read_res.content.as_deref(), Some("still-readable"));
    });
}

#[test]
fn unpin_session_on_no_pin_unpromoted_session_clears_vfs_and_bumps_reset_gen() {
    run(async {
        let (kernel, storage, _backend, cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-unpinned-vfs";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "draft.txt".to_owned(),
                    content: "ephemeral".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(!vfs_entries(&storage).is_empty());
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 0 }
        );

        unpin_session(&kernel, sid).await.unwrap();
        assert_eq!(cf_clear.clears.load(Ordering::SeqCst), 1);
        assert!(vfs_entries(&storage).is_empty());
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );
    });
}

#[test]
fn clear_and_unpin_delete_stale_repo_hydration_seed_descriptor() {
    run(async {
        let (kernel, _storage, _backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-hydration-reset";
        let seed = RepoHydration {
            remote_url: Some("https://example.invalid/repo.git".to_owned()),
            branch: Some("main".to_owned()),
            commit: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            bundle_base64: None,
            patch: None,
            untracked_files: BTreeMap::new(),
        };

        kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&json!({ "session_id": sid, "hydration": seed })).unwrap(),
            )
            .await
            .unwrap();
        let before: Option<RepoHydration> = kernel
            .call_service(
                services::WORKSPACE,
                "get_hydration",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(before.is_some());

        kernel
            .call_service(
                CF_COMPUTE_SERVICE,
                "clear",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap();
        let after_clear: Option<RepoHydration> = kernel
            .call_service(
                services::WORKSPACE,
                "get_hydration",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(after_clear.is_none());

        kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&json!({ "session_id": sid, "hydration": seed })).unwrap(),
            )
            .await
            .unwrap();
        unpin_session(&kernel, sid).await.unwrap();
        let after_unpin: Option<RepoHydration> = kernel
            .call_service(
                services::WORKSPACE,
                "get_hydration",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert!(after_unpin.is_none());
    });
}

#[test]
fn paused_isolate_run_finishing_after_clear_commits_nothing_and_returns_workspace_reset() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-clear-vs-js";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "prep.txt".to_owned(),
                    content: "seed-v1".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        {
            let mut writes = backend.isolate_js_writes.lock().unwrap();
            writes.insert("prep.txt".to_owned(), "resurrected".to_owned());
            writes.insert("new-after-clear.txt".to_owned(), "must-not-land".to_owned());
        }
        let (js_tx, js_rx) = futures_channel::oneshot::channel();
        *backend.isolate_js_gate.lock().unwrap() = Some(js_rx);

        let mut js_fut = Box::pin(kernel.call_service(
            services::CODEMODE,
            "run",
            Payload::json(&CodeModeRunReq {
                session_id: sid.to_owned(),
                code: "fs.writeFile('new-after-clear.txt', 'must-not-land')".to_owned(),
                language: "js".to_owned(),
                backend: ExecBackendHint::Auto,
                timeout_ms: None,
                cwd: None,
            })
            .unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(js_fut.as_mut().poll(&mut cx).is_pending());

        kernel
            .call_service(
                CF_COMPUTE_SERVICE,
                "clear",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap();
        assert!(vfs_entries(&storage).is_empty());
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );

        js_tx.send(()).unwrap();
        let js_err = js_fut.await.unwrap_err();
        assert!(
            matches!(js_err, KernelError::Plugin { ref code, .. } if code == "workspace_reset")
        );
        assert!(vfs_entries(&storage).is_empty());
    });
}

#[test]
fn parse_workspace_owner_deserializes_legacy_records_without_reset_gen() {
    assert_eq!(
        parse_workspace_owner(None),
        WorkspaceOwner::Vfs { reset_gen: 0 }
    );
    assert_eq!(
        parse_workspace_owner(Some(json!({ "state": "vfs" }))),
        WorkspaceOwner::Vfs { reset_gen: 0 }
    );
    assert_eq!(
        parse_workspace_owner(Some(json!({ "state": "container" }))),
        WorkspaceOwner::Container { reset_gen: 0 }
    );
    assert_eq!(
        parse_workspace_owner(Some(json!({ "promoted": true }))),
        WorkspaceOwner::Container { reset_gen: 0 }
    );
    assert_eq!(
        parse_workspace_owner(Some(json!({ "state": "promoting", "since": 1234 }))),
        WorkspaceOwner::Promoting {
            since: 1234,
            reset_gen: 0,
        }
    );
    assert_eq!(
        parse_workspace_owner(Some(json!({ "state": "vfs", "reset_gen": 7 }))),
        WorkspaceOwner::Vfs { reset_gen: 7 }
    );
    assert_eq!(
        parse_workspace_owner(Some(
            json!({ "state": "promoting", "since": 5678, "reset_gen": 4 })
        )),
        WorkspaceOwner::Promoting {
            since: 5678,
            reset_gen: 4,
        }
    );
    assert_eq!(
        parse_workspace_owner(Some(json!({ "state": "container", "reset_gen": 9 }))),
        WorkspaceOwner::Container { reset_gen: 9 }
    );
}

#[test]
fn promoted_file_sizes_uses_metadata_endpoint_and_never_calls_snapshot() {
    run(async {
        let (kernel, _storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-file-sizes";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "src/main.rs".to_owned(),
                    content: "fn main() {}".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        kernel
            .call_service(
                services::WORKSPACE,
                "promote",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap();

        let sizes_val: Value = kernel
            .call_service(
                services::WORKSPACE,
                "file_sizes",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(sizes_val["files"]["src/main.rs"], json!(12));
        assert_eq!(backend.file_sizes_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.snapshot_calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn paused_promotion_late_hydrate_after_clear_is_refused_with_workspace_reset() {
    run(async {
        let (kernel, storage, backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-promote-vs-clear";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "old.txt".to_owned(),
                    content: "pre-clear-seed".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let (prom_tx, prom_rx) = futures_channel::oneshot::channel();
        *backend.promote_gate.lock().unwrap() = Some(prom_rx);

        let mut promote_fut = Box::pin(kernel.call_service(
            services::WORKSPACE,
            "promote",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(promote_fut.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Promoting { reset_gen: 0, .. }
        ));

        kernel
            .call_service(
                CF_COMPUTE_SERVICE,
                "clear",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );
        assert!(vfs_entries(&storage).is_empty());

        prom_tx.send(()).unwrap();
        let err = promote_fut.await.unwrap_err();
        assert!(
            matches!(err, KernelError::Plugin { ref code, .. } if code == "workspace_reset"),
            "expected workspace_reset, got {err:?}"
        );
        assert_eq!(backend.promote_calls.load(Ordering::SeqCst), 0);
        assert!(backend.files.lock().unwrap().is_empty());
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );
    });
}

#[test]
fn js_and_reads_admitted_during_clear_wait_and_see_clean_vfs() {
    run(async {
        let (kernel, storage, backend, cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-js-during-clear";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "old.txt".to_owned(),
                    content: "old-secret".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let (c_tx, c_rx) = futures_channel::oneshot::channel();
        *cf_clear.clear_gate.lock().unwrap() = Some(c_rx);
        let mut clear_fut = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(clear_fut.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Resetting { reset_gen: 1, .. }
        ));

        let mut read_fut = Box::pin(kernel.call_service(
            services::WORKSPACE,
            "read_file",
            Payload::json(&ReadFileReq {
                session_id: sid.to_owned(),
                path: "old.txt".to_owned(),
            })
            .unwrap(),
        ));
        let mut js_fut = Box::pin(kernel.call_service(
            services::CODEMODE,
            "run",
            Payload::json(&CodeModeRunReq {
                session_id: sid.to_owned(),
                code: "return fs.list()".to_owned(),
                language: "js".to_owned(),
                backend: ExecBackendHint::Auto,
                timeout_ms: None,
                cwd: None,
            })
            .unwrap(),
        ));
        assert!(read_fut.as_mut().poll(&mut cx).is_pending());
        assert!(js_fut.as_mut().poll(&mut cx).is_pending());

        c_tx.send(()).unwrap();
        let (clear_res, read_res, js_res) =
            futures_util::future::join3(clear_fut, read_fut, js_fut).await;
        clear_res.unwrap();
        let read_out: ReadFileRes = read_res.unwrap().parse_json().unwrap();
        assert_eq!(read_out.content, None);
        js_res.unwrap();
        assert!(backend.exec_calls.lock().unwrap()[0].workspace_files.is_empty());
        assert!(vfs_entries(&storage).is_empty());
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );
    });
}

#[test]
fn two_overlapping_clears_coalesce_into_one_reset_and_expired_takeover_keeps_same_gen() {
    run(async {
        let (kernel, storage, _backend, cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-coalesce-clears";

        let (c_tx, c_rx) = futures_channel::oneshot::channel();
        *cf_clear.clear_gate.lock().unwrap() = Some(c_rx);
        let mut clear_a = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(clear_a.as_mut().poll(&mut cx).is_pending());

        let mut clear_b = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        assert!(clear_b.as_mut().poll(&mut cx).is_pending());
        assert_eq!(cf_clear.clears.load(Ordering::SeqCst), 1);

        c_tx.send(()).unwrap();
        let (res_a, res_b) = futures_util::future::join(clear_a, clear_b).await;
        res_a.unwrap();
        res_b.unwrap();
        assert_eq!(cf_clear.clears.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 1 }
        );

        let expired_since = now_ms().saturating_sub(RESETTING_STALE_MS + 1_000);
        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "resetting", "since": expired_since, "reset_gen": 5 }),
        );
        kernel
            .call_service(
                CF_COMPUTE_SERVICE,
                "clear",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Vfs { reset_gen: 5 }
        );
    });
}

#[test]
fn first_attempt_container_busy_restores_prior_owner_and_coalesced_caller_errors() {
    run(async {
        let (kernel, storage, _backend, cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-busy-rollback";

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "container", "reset_gen": 2 }),
        );

        let (c_tx, c_rx) = futures_channel::oneshot::channel();
        *cf_clear.clear_gate.lock().unwrap() = Some(c_rx);
        *cf_clear.fail_clear_code.lock().unwrap() = Some("container_busy".to_owned());

        let mut clear_a = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(clear_a.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Resetting { reset_gen: 3, .. }
        ));

        let mut clear_b = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        assert!(clear_b.as_mut().poll(&mut cx).is_pending());

        c_tx.send(()).unwrap();
        let (res_a, res_b) = futures_util::future::join(clear_a, clear_b).await;
        assert!(matches!(
            res_a.unwrap_err(),
            KernelError::Plugin { ref code, .. } if code == "container_busy"
        ));
        assert!(matches!(
            res_b.unwrap_err(),
            KernelError::Plugin { ref code, .. } if code == "container_busy"
        ));
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 2 }
        );
    });
}

#[test]
fn displaced_claimant_returns_workspace_resetting_and_coalesced_waiter_accepts_promoted_target_gen() {
    run(async {
        let (kernel, storage, _backend, cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-displaced-claimant";

        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "keep.txt".to_owned(),
                    content: "must-not-be-wiped-by-stale-claimant".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let (a_tx, a_rx) = futures_channel::oneshot::channel();
        *cf_clear.clear_gate.lock().unwrap() = Some(a_rx);
        let mut clear_a = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid })).unwrap(),
        ));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(clear_a.as_mut().poll(&mut cx).is_pending());

        let expired_since = now_ms().saturating_sub(RESETTING_STALE_MS + 1_000);
        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "resetting", "since": expired_since, "reset_gen": 1 }),
        );
        std::thread::sleep(std::time::Duration::from_millis(2));

        *cf_clear.fail_clear_code.lock().unwrap() = Some("container_busy".to_owned());
        let b_err = kernel
            .call_service(
                CF_COMPUTE_SERVICE,
                "clear",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap_err();
        assert!(matches!(b_err, KernelError::Plugin { ref code, .. } if code == "container_busy"));
        assert!(matches!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Resetting { reset_gen: 1, .. }
        ));

        a_tx.send(()).unwrap();
        let a_err = clear_a.await.unwrap_err();
        assert!(
            matches!(a_err, KernelError::Plugin { ref code, .. } if code == "workspace_resetting")
        );
        assert!(!vfs_entries(&storage).is_empty());

        let sid2 = "sess-coalesce-promoted";
        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid2.to_owned()),
            json!({ "state": "resetting", "since": now_ms().max(1), "reset_gen": 3 }),
        );
        let mut waiter = Box::pin(kernel.call_service(
            CF_COMPUTE_SERVICE,
            "clear",
            Payload::json(&json!({ "session_id": sid2 })).unwrap(),
        ));
        assert!(waiter.as_mut().poll(&mut cx).is_pending());

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid2.to_owned()),
            json!({ "state": "container", "reset_gen": 3 }),
        );
        assert!(reset_completed(
            WorkspaceOwner::Container { reset_gen: 3 },
            3
        ));
        assert!(!reset_completed(
            WorkspaceOwner::Resetting {
                since: 1,
                reset_gen: 3,
            },
            3
        ));
        waiter.await.unwrap();
    });
}

#[test]
fn admit_workspace_route_and_sync_refuse_resetting_and_promoting_before_forward() {
    run(async {
        let (kernel, storage, _backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-direct-gate";

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "resetting", "since": now_ms().max(1), "reset_gen": 2 }),
        );
        let gate_err = admit_workspace_route_kernel(&kernel, sid)
            .await
            .unwrap_err();
        assert!(
            matches!(gate_err, KernelError::Plugin { ref code, .. } if code == "workspace_resetting")
        );
        let sync_err = sync_workspace_payload(
            &kernel,
            sid,
            &json!({ "files": { "x.txt": "nope" }, "baseline": true }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(sync_err, KernelError::Plugin { ref code, .. } if code == "workspace_resetting")
        );
        assert!(vfs_entries(&storage).is_empty());

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "promoting", "since": now_ms().max(1), "reset_gen": 2 }),
        );
        let prom_err = admit_workspace_route_kernel(&kernel, sid)
            .await
            .unwrap_err();
        assert!(
            matches!(prom_err, KernelError::Plugin { ref code, .. } if code == "promotion_in_progress")
        );
    });
}

#[test]
fn clear_vfs_fails_closed_on_storage_delete_error() {
    run(async {
        let (kernel, storage, _backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-clear-vfs-err";
        kernel
            .call_service(
                services::WORKSPACE,
                "write_file",
                Payload::json(&WriteFileReq {
                    session_id: sid.to_owned(),
                    path: "keep.txt".to_owned(),
                    content: "data".to_owned(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        *storage.fail_delete.lock().unwrap() = true;
        let err = kernel
            .call_service(
                services::WORKSPACE,
                "clear_vfs",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "kernel"));
    });
}

#[test]
fn set_hydration_and_explicit_sleep_are_refused_during_resetting_and_promoting() {
    run(async {
        let (kernel, storage, _backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let sid = "sess-hydration-sleep-gate";
        let initial_seed = RepoHydration {
            remote_url: Some("https://example.invalid/initial.git".to_owned()),
            branch: Some("main".to_owned()),
            commit: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned()),
            bundle_base64: None,
            patch: None,
            untracked_files: BTreeMap::new(),
        };
        let replacement_seed = RepoHydration {
            remote_url: Some("https://example.invalid/new.git".to_owned()),
            branch: Some("feat".to_owned()),
            commit: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()),
            bundle_base64: None,
            patch: None,
            untracked_files: BTreeMap::new(),
        };

        kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&json!({ "session_id": sid, "hydration": initial_seed })).unwrap(),
            )
            .await
            .unwrap();

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "resetting", "since": now_ms().max(1), "reset_gen": 1 }),
        );
        let reset_err = kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&json!({ "session_id": sid, "hydration": replacement_seed }))
                    .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(reset_err, KernelError::Plugin { ref code, .. } if code == "workspace_resetting")
        );

        let ctx = boot_ctx_with_storage(Arc::clone(&storage));
        let sleep_err = admit_workspace_route(&ctx, sid).await.unwrap_err();
        assert!(
            matches!(sleep_err, KernelError::Plugin { ref code, .. } if code == "workspace_resetting")
        );
        assert_eq!(plugin_error_status("workspace_resetting"), 409);
        assert_eq!(plugin_error_status("workspace_reset"), 409);

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "promoting", "since": now_ms().max(1), "reset_gen": 1 }),
        );
        let prom_err = kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&json!({ "session_id": sid, "hydration": replacement_seed }))
                    .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(prom_err, KernelError::Plugin { ref code, .. } if code == "promotion_in_progress")
        );

        storage.entries.lock().unwrap().insert(
            ("compute_cf_owner".to_owned(), sid.to_owned()),
            json!({ "state": "vfs", "reset_gen": 1 }),
        );
        let stored: Option<RepoHydration> = kernel
            .call_service(
                services::WORKSPACE,
                "get_hydration",
                Payload::json(&json!({ "session_id": sid })).unwrap(),
            )
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(
            stored.and_then(|h| h.remote_url).as_deref(),
            Some("https://example.invalid/initial.git")
        );
    });
}

#[test]
fn explicit_sleep_production_dispatch_paths_refuse_resetting_without_invoking_container() {
    run(async {
        let (kernel, storage, _backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let ctx = boot_ctx_with_storage(Arc::clone(&storage));
        let sid = "sess-explicit-sleep-dispatch";

        set_workspace_owner(
            &ctx,
            sid,
            WorkspaceOwner::Resetting {
                since: now_ms().max(1),
                reset_gen: 1,
            },
        )
        .await
        .unwrap();

        let sleep_calls = Arc::new(AtomicUsize::new(0));

        let calls_session = Arc::clone(&sleep_calls);
        let session_err = dispatch_session_sleep(&kernel, sid, move |_sid| async move {
            calls_session.fetch_add(1, Ordering::SeqCst);
            Ok::<Value, KernelError>(json!({ "state": "sleeping" }))
        })
        .await
        .unwrap_err();
        match session_err {
            KernelError::Plugin { ref code, .. } => {
                assert_eq!(code, "workspace_resetting");
                assert_eq!(plugin_error_status(code), 409);
            }
            other => panic!("expected workspace_resetting from compute/sleep, got {other:?}"),
        }
        assert_eq!(sleep_calls.load(Ordering::SeqCst), 0);

        let calls_service = Arc::clone(&sleep_calls);
        let service_err = dispatch_compute_sleep(
            &ctx,
            Payload::json(&json!({ "session_id": sid })).unwrap(),
            move |_sid| async move {
                calls_service.fetch_add(1, Ordering::SeqCst);
                Ok::<Value, KernelError>(json!({ "state": "sleeping" }))
            },
        )
        .await
        .unwrap_err();
        match service_err {
            KernelError::Plugin { ref code, .. } => {
                assert_eq!(code, "workspace_resetting");
                assert_eq!(plugin_error_status(code), 409);
            }
            other => panic!("expected workspace_resetting from compute_cf sleep, got {other:?}"),
        }
        assert_eq!(sleep_calls.load(Ordering::SeqCst), 0);

        set_workspace_owner(&ctx, sid, WorkspaceOwner::Container { reset_gen: 1 })
            .await
            .unwrap();

        let calls_session_ok = Arc::clone(&sleep_calls);
        let session_ok = dispatch_session_sleep(&kernel, sid, move |called_sid| async move {
            assert_eq!(called_sid, sid);
            calls_session_ok.fetch_add(1, Ordering::SeqCst);
            json!({ "state": "sleeping" })
        })
        .await
        .unwrap();
        assert_eq!(session_ok["state"], "sleeping");
        assert_eq!(sleep_calls.load(Ordering::SeqCst), 1);

        let calls_service_ok = Arc::clone(&sleep_calls);
        let service_ok: Value = dispatch_compute_sleep(
            &ctx,
            Payload::json(&json!({ "session_id": sid })).unwrap(),
            move |called_sid| async move {
                assert_eq!(called_sid, sid);
                calls_service_ok.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "state": "sleeping" }))
            },
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
        assert_eq!(service_ok["state"], "sleeping");
        assert_eq!(sleep_calls.load(Ordering::SeqCst), 2);
    });
}

#[test]
fn ensure_from_persisted_wedged_container_hydrates_empty_with_reset_gen_and_returns_workspace_id() {
    run(async {
        let (kernel, storage, _backend, _cf_clear) = boot_mounted_sandbox_kernel();
        let ctx = boot_ctx_with_storage(Arc::clone(&storage));
        let sid = "sess-persisted-wedge";

        set_workspace_owner(&ctx, sid, WorkspaceOwner::Container { reset_gen: 7 })
            .await
            .unwrap();

        let owner = resolve_ensure_owner(&ctx, sid, true, || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(owner, WorkspaceOwner::Container { reset_gen: 7 });

        let health_calls = Arc::new(AtomicUsize::new(0));
        let hydrate_gens = Arc::new(Mutex::new(Vec::<u64>::new()));

        let hc = Arc::clone(&health_calls);
        let hg = Arc::clone(&hydrate_gens);
        let req = ComputeEnsureReq {
            session_id: sid.to_owned(),
            min_tier: Some(ComputeTier::Container),
            required_capabilities: Vec::new(),
        };
        let res = ensure_session(req, true, move |_sid| {
            let hc = Arc::clone(&hc);
            let hg = Arc::clone(&hg);
            async move {
                ensure_container_awake(
                    owner.is_container(),
                    owner.reset_gen(),
                    move || {
                        let n = hc.fetch_add(1, Ordering::SeqCst);
                        async move {
                            if n == 0 {
                                Ok(r#"{"ok":true,"generation":"gen-2","hydrated":false,"workspace_id":null}"#.to_owned())
                            } else {
                                Ok(r#"{"ok":true,"generation":"gen-2","hydrated":true,"workspace_id":"ws-2"}"#.to_owned())
                            }
                        }
                    },
                    move |reset_gen| {
                        let hg = Arc::clone(&hg);
                        async move {
                            hg.lock().unwrap().push(reset_gen);
                            Ok(())
                        }
                    },
                )
                .await
            }
        })
        .await
        .unwrap();

        assert_eq!(res.tier, ComputeTier::Container);
        assert_eq!(res.generation.as_deref(), Some("gen-2"));
        assert_eq!(res.workspace_id.as_deref(), Some("ws-2"));
        assert_eq!(health_calls.load(Ordering::SeqCst), 2);
        assert_eq!(*hydrate_gens.lock().unwrap(), vec![7]);
        assert_eq!(
            workspace_owner_kernel(&kernel, sid).await.unwrap(),
            WorkspaceOwner::Container { reset_gen: 7 }
        );
    });
}

#[test]
fn ensure_container_awake_refuses_empty_hydrate_on_initial_promotion_loss_or_malformed_health() {
    run(async {
        assert_eq!(
            parse_ensure_health(r#"{"ok":true,"generation":"g1","hydrated":false,"workspace_id":null}"#),
            Ok(EnsureHealth::Unhydrated)
        );
        assert!(parse_ensure_health(r#"{"ok":true,"generation":"g1","hydrated":true,"workspace_id":null}"#).is_err());
        assert!(parse_ensure_health(r#"{"ok":true,"generation":"g1","hydrated":false,"workspace_id":"  "}"#).is_err());
        assert!(parse_ensure_health(r#"{"ok":true,"generation":"g1"}"#).is_err());

        let hydrate_calls = Arc::new(AtomicUsize::new(0));

        let hc1 = Arc::clone(&hydrate_calls);
        let init_err = ensure_container_awake(
            false,
            0,
            || async {
                Ok(r#"{"ok":true,"generation":"g1","hydrated":false,"workspace_id":null}"#.to_owned())
            },
            move |_| {
                let hc1 = Arc::clone(&hc1);
                async move {
                    hc1.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(init_err, KernelError::Plugin { ref code, .. } if code == "ensure_failed"));

        let hc2 = Arc::clone(&hydrate_calls);
        let loss_err = ensure_container_awake(
            true,
            3,
            || async {
                Err(KernelError::plugin(
                    "workspace_lost_unexpectedly",
                    "container stopped without a committed workspace snapshot",
                ))
            },
            move |_| {
                let hc2 = Arc::clone(&hc2);
                async move {
                    hc2.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(loss_err, KernelError::Plugin { ref code, .. } if code == "workspace_lost_unexpectedly")
        );

        let hc3 = Arc::clone(&hydrate_calls);
        let malformed_err = ensure_container_awake(
            true,
            3,
            || async {
                Ok(r#"{"ok":true,"generation":"g1","hydrated":true,"workspace_id":null}"#.to_owned())
            },
            move |_| {
                let hc3 = Arc::clone(&hc3);
                async move {
                    hc3.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(malformed_err, KernelError::Plugin { ref code, .. } if code == "ensure_failed")
        );
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 0);

        let fence_err = ensure_container_awake(
            true,
            3,
            || async {
                Ok(r#"{"ok":true,"generation":"g1","hydrated":false,"workspace_id":null}"#.to_owned())
            },
            |reset_gen| async move {
                assert_eq!(reset_gen, 3);
                Err(KernelError::plugin(
                    "workspace_reset",
                    "Session workspace was reset during promotion; retry the request",
                ))
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(fence_err, KernelError::Plugin { ref code, .. } if code == "workspace_reset")
        );
    });
}

#[test]
fn promotion_wait_settles_beyond_old_five_second_poll_budget() {
    run(async {
        let storage = Arc::new(SharedKvStorage::default());
        let ctx = boot_ctx_with_storage(Arc::clone(&storage));
        let sid = "sess-long-promotion";
        set_workspace_owner(
            &ctx,
            sid,
            WorkspaceOwner::Promoting {
                since: now_ms(),
                reset_gen: 0,
            },
        )
        .await
        .unwrap();

        let mut wait_fut = Box::pin(wait_for_promotion_settle(&ctx, sid));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..150 {
            assert!(wait_fut.as_mut().poll(&mut cx).is_pending());
        }

        set_workspace_owner(&ctx, sid, WorkspaceOwner::Container { reset_gen: 0 })
            .await
            .unwrap();
        let settled = wait_fut.await.unwrap();
        assert_eq!(settled, WorkspaceOwner::Container { reset_gen: 0 });
    });
}

use nacho_contracts::compute::{ComputeState, UnpinSessionReq};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{DeleteFileReq, SnapshotReq, SnapshotRes};
use nacho_kernel::{Context, Kernel, KernelError, Payload};

pub fn should_reset_container(state: ComputeState) -> bool {
    matches!(state, ComputeState::Awake | ComputeState::Waking)
}

pub async fn unpin_session(kernel: &Kernel, session_id: &str) -> Result<Payload, KernelError> {
    let req = UnpinSessionReq {
        session_id: session_id.to_owned(),
    };
    kernel
        .call_service(services::COMPUTE, "unpin_session", Payload::json(&req)?)
        .await
}

pub async fn invoke_tool(
    ctx: &Context,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    nacho_compute_local::invoke_builtin_tool(ctx, request).await
}

pub async fn clear_session_vfs(ctx: &Context, session_id: &str) -> Result<(), KernelError> {
    let snap_out = ctx
        .call_service(
            services::WORKSPACE,
            "snapshot",
            Payload::json(&SnapshotReq {
                session_id: session_id.to_owned(),
            })?,
        )
        .await?;
    let snap: SnapshotRes = snap_out.parse_json()?;
    for path in snap.files.keys() {
        let _ = ctx
            .call_service(
                services::WORKSPACE,
                "delete_file",
                Payload::json(&DeleteFileReq {
                    session_id: session_id.to_owned(),
                    path: path.clone(),
                })?,
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    use nacho_contracts::workspace::{ReadFileReq, ReadFileRes, WriteFileReq};
    use nacho_kernel::{BoxFuture, Kernel, Manifest, PluginInstance};
    use serde_json::{Value, json};

    use super::*;

    #[derive(Default)]
    struct FakeWorkspace {
        files: Mutex<BTreeMap<String, String>>,
        fail_delete: Mutex<bool>,
    }

    impl PluginInstance for FakeWorkspace {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.workspace".to_owned(),
                version: "0.1.0".to_owned(),
                provides: vec![services::WORKSPACE.to_owned()],
                requires: Vec::new(),
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let _ = ctx.provide_service(services::WORKSPACE)?;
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
                    "read_file" => {
                        let req: ReadFileReq = input.parse_json()?;
                        let content = self.files.lock().unwrap().get(&req.path).cloned();
                        Payload::json(&ReadFileRes { content })
                    }
                    "write_file" => {
                        let req: WriteFileReq = input.parse_json()?;
                        self.files.lock().unwrap().insert(req.path, req.content);
                        Payload::json(&Value::Null)
                    }
                    "snapshot" => {
                        let files = self.files.lock().unwrap().clone();
                        Payload::json(&SnapshotRes { files })
                    }
                    "delete_file" => {
                        if *self.fail_delete.lock().unwrap() {
                            return Err(KernelError::plugin("delete_failed", "disk error"));
                        }
                        let req: DeleteFileReq = input.parse_json()?;
                        self.files.lock().unwrap().remove(&req.path);
                        Payload::json(&Value::Null)
                    }
                    other => Err(KernelError::plugin("unknown_method", other)),
                }
            })
        }
    }

    struct CaptureCtx {
        ctx: Mutex<Option<Context>>,
    }

    impl PluginInstance for CaptureCtx {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.capture".to_owned(),
                version: "0.1.0".to_owned(),
                provides: Vec::new(),
                requires: vec![services::WORKSPACE.to_owned()],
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

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
                return out;
            }
        }
    }

    fn boot_test_ctx() -> (Arc<FakeWorkspace>, Context) {
        let kernel = Kernel::new();
        let ws = Arc::new(FakeWorkspace::default());
        let cap = Arc::new(CaptureCtx {
            ctx: Mutex::new(None),
        });
        run(kernel.register_plugin(ws.clone(), Payload::empty())).unwrap();
        run(kernel.register_plugin(cap.clone(), Payload::empty())).unwrap();
        let ctx = cap.ctx.lock().unwrap().clone().unwrap();
        (ws, ctx)
    }

    #[test]
    fn edit_file_rejects_empty_old_text_and_preserves_bytes() {
        let (ws, ctx) = boot_test_ctx();
        ws.files
            .lock()
            .unwrap()
            .insert("app.rs".to_owned(), "fn main() {}".to_owned());
        let req = InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "edit_file".to_owned(),
            arguments: json!({ "path": "app.rs", "old_text": "", "new_text": "x" }),
            parent_call_id: None,
        };
        let err = run(invoke_tool(&ctx, &req)).unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "invalid_arguments"));
        assert_eq!(
            ws.files.lock().unwrap().get("app.rs").map(String::as_str),
            Some("fn main() {}")
        );
    }

    #[test]
    fn clear_session_vfs_fails_closed_on_delete_error_and_skips_sleeping_reset() {
        assert!(!should_reset_container(ComputeState::Sleeping));
        assert!(!should_reset_container(ComputeState::IsolateOnly));
        assert!(!should_reset_container(ComputeState::None));
        assert!(should_reset_container(ComputeState::Awake));
        assert!(should_reset_container(ComputeState::Waking));

        let (ws, ctx) = boot_test_ctx();
        ws.files
            .lock()
            .unwrap()
            .insert("keep.txt".to_owned(), "data".to_owned());
        *ws.fail_delete.lock().unwrap() = true;
        let err = run(clear_session_vfs(&ctx, "s1")).unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "delete_failed"));
    }

    #[derive(Default)]
    struct FakeStorage {
        kv: Mutex<BTreeMap<(String, String), Value>>,
    }

    impl PluginInstance for FakeStorage {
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
                let _ = ctx.provide_service(services::STORAGE)?;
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
                let val: Value = input.parse_json()?;
                match method {
                    "kv_get" => {
                        let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                        let key = val["key"].as_str().unwrap_or_default().to_owned();
                        let found = self.kv.lock().unwrap().get(&(ns, key)).cloned();
                        Payload::json(&json!({ "value": found }))
                    }
                    "kv_put" => {
                        let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                        let key = val["key"].as_str().unwrap_or_default().to_owned();
                        self.kv.lock().unwrap().insert((ns, key), val["value"].clone());
                        Payload::json(&Value::Null)
                    }
                    "kv_delete" => {
                        let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                        let key = val["key"].as_str().unwrap_or_default().to_owned();
                        self.kv.lock().unwrap().remove(&(ns, key));
                        Payload::json(&Value::Null)
                    }
                    "kv_list" => {
                        let ns = val["namespace"].as_str().unwrap_or_default();
                        let prefix = val["prefix"].as_str().unwrap_or_default();
                        let entries: Vec<Value> = self
                            .kv
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
                            .map(|((_, k), v)| json!({ "key": k, "value": v }))
                            .collect();
                        Payload::json(&json!({ "entries": entries }))
                    }
                    other => Err(KernelError::plugin("unknown_method", other)),
                }
            })
        }
    }

    #[derive(Default)]
    struct FakeCfProvider {
        fail_clear: Mutex<bool>,
        clear_calls: Mutex<Vec<String>>,
    }

    impl PluginInstance for FakeCfProvider {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.cf.provider".to_owned(),
                version: "0.1.0".to_owned(),
                provides: vec!["service.compute.cloudflare".to_owned()],
                requires: vec![services::COMPUTE.to_owned()],
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let _ = ctx.provide_service("service.compute.cloudflare")?;
                let reg = json!({
                    "provider": {
                        "id": "cloudflare",
                        "plugin_id": "test.cf.provider",
                        "service": "service.compute.cloudflare",
                        "label": "CF",
                        "description": "CF",
                        "tier": "container",
                        "priority": 60,
                        "admission": "open",
                        "capabilities": ["workspace_files", "shell"]
                    }
                });
                let _ = ctx
                    .call_service(services::COMPUTE, "register", Payload::json(&reg)?)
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
                let val: Value = input.parse_json()?;
                let sid = val["session_id"].as_str().unwrap_or_default().to_owned();
                match method {
                    "capacity" => Payload::json(&json!({
                        "admission": "open",
                        "available_slots": null,
                        "active_sessions": 0
                    })),
                    "ensure" => Payload::json(&json!({
                        "session_id": sid,
                        "provider_id": "cloudflare",
                        "service": "service.compute.cloudflare",
                        "tier": "container",
                        "generation": "gen-1",
                        "capabilities": ["workspace_files", "shell"]
                    })),
                    "clear" => {
                        self.clear_calls.lock().unwrap().push(sid);
                        if *self.fail_clear.lock().unwrap() {
                            return Err(KernelError::plugin("clear_failed", "r2 error"));
                        }
                        Payload::json(&Value::Null)
                    }
                    other => Err(KernelError::plugin("unknown_method", other)),
                }
            })
        }
    }

    #[test]
    fn unpin_session_clears_pin_on_success_and_retains_pin_on_provider_clear_failure() {
        let kernel = Kernel::new();
        let storage = Arc::new(FakeStorage::default());
        let registry = Arc::new(nacho_compute_registry::ComputeRegistryNativePlugin::new());
        let provider = Arc::new(FakeCfProvider::default());
        run(kernel.register_plugin(storage, Payload::empty())).unwrap();
        run(kernel.register_plugin(registry, Payload::empty())).unwrap();
        run(kernel.register_plugin(provider.clone(), Payload::empty())).unwrap();

        let ensure_req = json!({ "session_id": "s-do", "required_capabilities": ["shell"] });
        let _ = run(kernel.call_service(
            services::COMPUTE,
            "ensure",
            Payload::json(&ensure_req).unwrap(),
        ))
        .unwrap();

        *provider.fail_clear.lock().unwrap() = true;
        let err = run(unpin_session(&kernel, "s-do")).unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "clear_failed"));
        let still_pinned: Value = run(kernel.call_service(
            services::COMPUTE,
            "get_session_compute",
            Payload::json(&json!({ "session_id": "s-do" })).unwrap(),
        ))
        .unwrap()
        .parse_json()
        .unwrap();
        assert_eq!(still_pinned["pin"]["provider_id"], json!("cloudflare"));

        *provider.fail_clear.lock().unwrap() = false;
        let _ = run(unpin_session(&kernel, "s-do")).unwrap();
        let after_unpin: Value = run(kernel.call_service(
            services::COMPUTE,
            "get_session_compute",
            Payload::json(&json!({ "session_id": "s-do" })).unwrap(),
        ))
        .unwrap()
        .parse_json()
        .unwrap();
        assert!(after_unpin["pin"].is_null());
        assert_eq!(provider.clear_calls.lock().unwrap().len(), 2);
    }
}

use nacho_contracts::compute::ComputeState;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{DeleteFileReq, SnapshotReq, SnapshotRes};
use nacho_kernel::{Context, KernelError, Payload};

pub fn should_reset_container(state: ComputeState) -> bool {
    matches!(state, ComputeState::Awake | ComputeState::Waking)
}

pub fn effective_cwd(session_cwd: &str, requested_cwd: Option<&str>) -> String {
    requested_cwd
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map_or_else(|| session_cwd.to_owned(), str::to_owned)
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

    use nacho_codemode::CodeModeNativePlugin;
    use nacho_contracts::exec::{ExecBackendHint, ExecRequest, ExecResult};
    use nacho_contracts::storage::{KvGetRes, KvListRes};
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
    struct FakeStorage;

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
            _input: Payload,
        ) -> BoxFuture<'a, Result<Payload, KernelError>> {
            Box::pin(async move {
                match method {
                    "kv_get" => Payload::json(&KvGetRes { value: None }),
                    "kv_list" => Payload::json(&KvListRes {
                        entries: Vec::new(),
                    }),
                    "kv_put" | "kv_delete" => Payload::json(&Value::Null),
                    other => Err(KernelError::plugin("unknown_method", other)),
                }
            })
        }
    }

    #[derive(Default)]
    struct FakeExec {
        last_req: Mutex<Option<ExecRequest>>,
    }

    impl PluginInstance for FakeExec {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.exec".to_owned(),
                version: "0.1.0".to_owned(),
                provides: vec![services::EXEC.to_owned()],
                requires: Vec::new(),
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let _ = ctx.provide_service(services::EXEC)?;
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
                if method != "exec" {
                    return Err(KernelError::plugin("unknown_method", method));
                }
                let req: ExecRequest = input.parse_json()?;
                *self.last_req.lock().unwrap() = Some(req);
                Payload::json(&ExecResult {
                    stdout: "ok".to_owned(),
                    stderr: String::new(),
                    exit_code: 0,
                    file_changes: BTreeMap::new(),
                    deleted_files: Vec::new(),
                    backend_used: "cf-container".to_owned(),
                })
            })
        }
    }

    #[test]
    fn effective_cwd_prefers_explicit_request_over_session_cwd() {
        assert_eq!(effective_cwd("old", Some("packages/app")), "packages/app");
        assert_eq!(effective_cwd("old", Some("  ")), "old");
        assert_eq!(effective_cwd("old", None), "old");
    }

    #[test]
    fn invoke_tool_run_command_preserves_cwd_and_container_backend() {
        let kernel = Kernel::new();
        let exec = Arc::new(FakeExec::default());
        let cap = Arc::new(CaptureCtx {
            ctx: Mutex::new(None),
        });
        run(kernel.register_plugin(Arc::new(FakeStorage), Payload::empty())).unwrap();
        run(kernel.register_plugin(exec.clone(), Payload::empty())).unwrap();
        run(kernel.register_plugin(Arc::new(CodeModeNativePlugin::new()), Payload::empty()))
            .unwrap();
        run(kernel.register_plugin(cap.clone(), Payload::empty())).unwrap();
        let ctx = cap.ctx.lock().unwrap().clone().unwrap();

        let req = InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "run_command".to_owned(),
            arguments: json!({
                "command": "pwd",
                "cwd": "packages/app",
                "backend": "container"
            }),
            parent_call_id: None,
        };
        let res = run(invoke_tool(&ctx, &req)).unwrap();
        assert!(res.ok);
        assert_eq!(res.backend_used.as_deref(), Some("cf-container"));
        let sent = exec.last_req.lock().unwrap().clone().unwrap();
        assert_eq!(sent.language, "shell");
        assert_eq!(sent.cwd.as_deref(), Some("packages/app"));
        assert_eq!(sent.backend, ExecBackendHint::Container);
    }
}

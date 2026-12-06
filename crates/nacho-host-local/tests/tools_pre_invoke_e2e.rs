use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, PreInvokePayload, RegisterToolReq};
use nacho_contracts::{services, topics};
use nacho_host_local::SqliteStoragePlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use nacho_tools_core::ToolsCoreNativePlugin;
use serde_json::{Value, json};

const GITHUB_SERVICE: &str = "service.test.github";
const GITHUB_TOOL: &str = "github_create_pr";

struct FakeGithubToolPlugin {
    calls: AtomicUsize,
}

impl FakeGithubToolPlugin {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn invocations(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl PluginInstance for FakeGithubToolPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.github-tool".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![GITHUB_SERVICE.to_owned()],
            requires: vec![services::TOOLS.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(GITHUB_SERVICE)?;
            let req = RegisterToolReq {
                plugin_id: "test.github-tool".to_owned(),
                service: GITHUB_SERVICE.to_owned(),
                def: ToolDef {
                    name: GITHUB_TOOL.to_owned(),
                    description: "create a pull request".to_owned(),
                    parameters: json!({ "type": "object" }),
                },
            };
            let _ = ctx
                .call_service(services::TOOLS, "register_tool", Payload::json(&req)?)
                .await?;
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
            if method != "invoke_tool" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            self.calls.fetch_add(1, Ordering::SeqCst);
            Payload::json(&InvokeToolRes {
                ok: true,
                summary: "created pr".to_owned(),
                output: "created pr #1".to_owned(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
                run_id: None,
                images: Vec::new(),
            })
        })
    }
}

enum GateAction {
    Pass,
    Halt(String),
    Fail(String),
    MutateArgs,
}

struct GatePlugin {
    id: String,
    priority: i32,
    action: GateAction,
    log: Arc<Mutex<Vec<String>>>,
}

impl GatePlugin {
    fn new(id: &str, priority: i32, action: GateAction, log: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            id: id.to_owned(),
            priority,
            action,
            log,
        }
    }
}

impl PluginInstance for GatePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: self.id.clone(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.intercept(topics::TOOLS_PRE_INVOKE, self.priority)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != topics::TOOLS_PRE_INVOKE {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut payload: PreInvokePayload = data.parse_json()?;
            self.log
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(format!("{}:{}", self.id, payload.tool_name));
            match &self.action {
                GateAction::Pass => Ok(InterceptOutcome::Pass(data)),
                GateAction::Halt(message) => {
                    payload.result = Some(InvokeToolRes {
                        ok: false,
                        summary: "blocked".to_owned(),
                        output: message.clone(),
                        file_path: None,
                        additions: 0,
                        deletions: 0,
                        backend_used: None,
                        exit_code: None,
                        run_id: None,
                        images: Vec::new(),
                    });
                    Ok(InterceptOutcome::Halt(Payload::json(&payload)?))
                }
                GateAction::Fail(message) => Err(KernelError::plugin("denied", message)),
                GateAction::MutateArgs => {
                    payload.arguments = json!({ "repo": "other/repo" });
                    Ok(InterceptOutcome::Pass(Payload::json(&payload)?))
                }
            }
        })
    }
}

async fn boot_kernel() -> Result<(Kernel, Arc<FakeGithubToolPlugin>), Box<dyn Error>> {
    let kernel = Kernel::new();
    let storage = Arc::new(SqliteStoragePlugin::in_memory()?);
    let github = Arc::new(FakeGithubToolPlugin::new());
    kernel.register_plugin(storage, Payload::empty()).await?;
    kernel
        .register_plugin(Arc::new(ToolsCoreNativePlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(
            Arc::clone(&github) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await?;
    Ok((kernel, github))
}

async fn invoke_github(kernel: &Kernel, args: Value) -> Result<InvokeToolRes, Box<dyn Error>> {
    let req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: GITHUB_TOOL.to_owned(),
        arguments: args,
        parent_call_id: None,
    };
    let out = kernel
        .call_service(services::TOOLS, "invoke", Payload::json(&req)?)
        .await?;
    Ok(out.parse_json()?)
}

#[tokio::test]
async fn passthrough_and_two_interceptor_composition() -> Result<(), Box<dyn Error>> {
    let (kernel, github) = boot_kernel().await?;
    let log = Arc::new(Mutex::new(Vec::new()));
    kernel
        .register_plugin(
            Arc::new(GatePlugin::new(
                "gate.one",
                10,
                GateAction::Pass,
                Arc::clone(&log),
            )),
            Payload::empty(),
        )
        .await?;
    kernel
        .register_plugin(
            Arc::new(GatePlugin::new(
                "gate.two",
                20,
                GateAction::Pass,
                Arc::clone(&log),
            )),
            Payload::empty(),
        )
        .await?;

    let res = invoke_github(&kernel, json!({ "repo": "acme/app" })).await?;
    assert!(res.ok);
    assert_eq!(res.output, "created pr #1");
    assert_eq!(github.invocations(), 1);
    assert_eq!(
        *log.lock().unwrap_or_else(|error| error.into_inner()),
        vec![
            format!("gate.one:{GITHUB_TOOL}"),
            format!("gate.two:{GITHUB_TOOL}"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn halt_short_circuits_without_executing_tool() -> Result<(), Box<dyn Error>> {
    let (kernel, github) = boot_kernel().await?;
    let log = Arc::new(Mutex::new(Vec::new()));
    kernel
        .register_plugin(
            Arc::new(GatePlugin::new(
                "gate.observer",
                10,
                GateAction::Pass,
                Arc::clone(&log),
            )),
            Payload::empty(),
        )
        .await?;
    kernel
        .register_plugin(
            Arc::new(GatePlugin::new(
                "gate.policy",
                20,
                GateAction::Halt("blocked by policy".to_owned()),
                Arc::clone(&log),
            )),
            Payload::empty(),
        )
        .await?;

    let res = invoke_github(&kernel, json!({ "repo": "acme/app" })).await?;
    assert!(!res.ok);
    assert_eq!(res.summary, "blocked");
    assert_eq!(res.output, "blocked by policy");
    assert_eq!(github.invocations(), 0);
    assert_eq!(
        *log.lock().unwrap_or_else(|error| error.into_inner()),
        vec![
            format!("gate.observer:{GITHUB_TOOL}"),
            format!("gate.policy:{GITHUB_TOOL}"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn error_propagation_fails_without_executing_tool() -> Result<(), Box<dyn Error>> {
    let (kernel, github) = boot_kernel().await?;
    let log = Arc::new(Mutex::new(Vec::new()));
    kernel
        .register_plugin(
            Arc::new(GatePlugin::new(
                "gate.error",
                10,
                GateAction::Fail("approval required".to_owned()),
                log,
            )),
            Payload::empty(),
        )
        .await?;

    let res = invoke_github(&kernel, json!({ "repo": "acme/app" })).await?;
    assert!(!res.ok);
    assert_eq!(res.output, "approval required");
    assert_eq!(github.invocations(), 0);
    Ok(())
}

#[tokio::test]
async fn mutated_payload_fails_closed_without_executing_tool() -> Result<(), Box<dyn Error>> {
    let (kernel, github) = boot_kernel().await?;
    let log = Arc::new(Mutex::new(Vec::new()));
    kernel
        .register_plugin(
            Arc::new(GatePlugin::new(
                "gate.mutate",
                10,
                GateAction::MutateArgs,
                log,
            )),
            Payload::empty(),
        )
        .await?;

    let res = invoke_github(&kernel, json!({ "repo": "acme/app" })).await?;
    assert!(!res.ok);
    assert!(res.output.contains("must not mutate"));
    assert_eq!(github.invocations(), 0);
    Ok(())
}

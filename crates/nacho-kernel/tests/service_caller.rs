use std::sync::{Arc, Mutex};

use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

const ECHO_SERVICE: &str = "service.test.echo_caller";
const LEGACY_SERVICE: &str = "service.test.legacy";

struct EchoCallerPlugin;

impl PluginInstance for EchoCallerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.echo-caller".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![ECHO_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(ECHO_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service_from<'a>(
        &'a self,
        caller: Option<&'a str>,
        _service: &'a str,
        _method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let caller = caller.map(str::to_owned);
        Box::pin(async move { Payload::json(&json!({ "caller": caller })) })
    }
}

struct LegacyPlugin;

impl PluginInstance for LegacyPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.legacy".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![LEGACY_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(LEGACY_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let method = method.to_owned();
        Box::pin(async move { Payload::json(&json!({ "method": method })) })
    }
}

#[derive(Default)]
struct ObservedCalls {
    direct: Option<Value>,
    forked: Option<Value>,
    legacy: Option<Value>,
}

struct CallerPlugin {
    id: &'static str,
    observed: Arc<Mutex<ObservedCalls>>,
}

impl PluginInstance for CallerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: self.id.to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: vec![ECHO_SERVICE.to_owned(), LEGACY_SERVICE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        let observed = Arc::clone(&self.observed);
        Box::pin(async move {
            let direct: Value = ctx
                .call_service(ECHO_SERVICE, "who", Payload::empty())
                .await?
                .parse_json()?;
            let forked_ctx = ctx.fork()?;
            let forked: Value = forked_ctx
                .call_service(ECHO_SERVICE, "who", Payload::empty())
                .await?
                .parse_json()?;
            let legacy: Value = ctx
                .call_service(LEGACY_SERVICE, "ping", Payload::empty())
                .await?
                .parse_json()?;
            if let Ok(mut guard) = observed.lock() {
                guard.direct = Some(direct);
                guard.forked = Some(forked);
                guard.legacy = Some(legacy);
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn service_receives_immediate_plugin_context_or_none_for_host() {
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(EchoCallerPlugin), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(LegacyPlugin), Payload::empty())
        .await
        .unwrap();
    let observed = Arc::new(Mutex::new(ObservedCalls::default()));
    let alpha = Arc::new(CallerPlugin {
        id: "test.alpha",
        observed: Arc::clone(&observed),
    });
    kernel
        .register_plugin(alpha, Payload::empty())
        .await
        .unwrap();

    let from_host: Value = kernel
        .call_service(ECHO_SERVICE, "who", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(from_host["caller"], Value::Null);

    let guard = observed.lock().unwrap();
    assert_eq!(guard.direct.as_ref().unwrap()["caller"], json!("test.alpha"));
    assert_eq!(guard.forked.as_ref().unwrap()["caller"], json!("test.alpha"));
    assert_eq!(guard.legacy.as_ref().unwrap()["method"], json!("ping"));
}

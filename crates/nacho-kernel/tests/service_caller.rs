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

struct CallerPlugin {
    id: &'static str,
    ctx: Mutex<Option<Context>>,
}

impl CallerPlugin {
    fn new(id: &'static str) -> Self {
        Self {
            id,
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Context {
        self.ctx.lock().unwrap().clone().unwrap()
    }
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
        *self.ctx.lock().unwrap() = Some(ctx);
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn service_receives_trusted_plugin_caller_or_none_for_host() {
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(EchoCallerPlugin), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(LegacyPlugin), Payload::empty())
        .await
        .unwrap();
    let alpha = Arc::new(CallerPlugin::new("test.alpha"));
    kernel
        .register_plugin(Arc::clone(&alpha) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();

    let from_host: Value = kernel
        .call_service(ECHO_SERVICE, "who", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(from_host["caller"], Value::Null);

    let ctx = alpha.context();
    let from_plugin: Value = ctx
        .call_service(ECHO_SERVICE, "who", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(from_plugin["caller"], json!("test.alpha"));

    let forked = ctx.fork().unwrap();
    let from_fork: Value = forked
        .call_service(ECHO_SERVICE, "who", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(from_fork["caller"], json!("test.alpha"));

    let legacy_from_plugin: Value = ctx
        .call_service(LEGACY_SERVICE, "ping", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(legacy_from_plugin["method"], json!("ping"));
}

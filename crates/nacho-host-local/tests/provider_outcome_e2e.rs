use std::error::Error;
use std::sync::Arc;

use nacho_contracts::agent::TurnRes;
use nacho_contracts::{services, topics};
use nacho_host_local::boot_full_kernel_with_options;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

const SESSION_ID: &str = "provider-outcome";
const MOCK_PROVIDER: &str = "service.test.failing_mock_provider";
const ERROR_CODE: &str = "rate_limited";
const ERROR_MESSAGE: &str = "Mock provider quota exhausted";

struct FailingMockProvider;

impl PluginInstance for FailingMockProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.failing-mock-provider".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MOCK_PROVIDER.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(MOCK_PROVIDER)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _: &'a str,
        method: &'a str,
        _: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            assert_eq!(method, "complete");
            Err(KernelError::plugin(ERROR_CODE, ERROR_MESSAGE))
        })
    }
}

#[tokio::test]
async fn native_provider_error_reaches_agent_done() -> Result<(), Box<dyn Error>> {
    let (kernel, rpc) = boot_full_kernel_with_options(None, true).await?;
    kernel
        .register_plugin(Arc::new(FailingMockProvider), Payload::empty())
        .await?;
    kernel
        .call_service(
            services::SESSION,
            "create_session",
            Payload::json(&json!({ "id": SESSION_ID, "title": "Provider outcome" }))?,
        )
        .await?;

    let mut notifications = rpc.subscribe_notifications();
    let turn: TurnRes = kernel
        .call_service(
            services::LOOP,
            "run_turn",
            Payload::json(&json!({
                "session_id": SESSION_ID,
                "prompt": "Complete with the failing mock provider",
                "model_config": { "provider": MOCK_PROVIDER, "model": "mock-v1" },
            }))?,
        )
        .await?
        .parse_json()?;

    let done = loop {
        let notification = notifications.try_recv()?;
        if notification.params["topic"] == topics::AGENT_DONE {
            break notification.params;
        }
    };
    assert_eq!(done["data"]["session_id"], SESSION_ID);
    assert_eq!(done["data"]["turn_id"], turn.turn_id);
    assert_eq!(done["data"]["error_code"], ERROR_CODE);
    assert_eq!(
        done["data"]["error"],
        format!("model error: {ERROR_MESSAGE}")
    );
    Ok(())
}

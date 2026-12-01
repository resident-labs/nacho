mod common;

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use nacho_host_local::WasmtimeLoader;
use nacho_kernel::{Kernel, Payload};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

async fn received(kernel: &Kernel) -> Result<u32, Box<dyn Error>> {
    loop {
        let res = kernel
            .call_service("fixture.events", "count", Payload::empty())
            .await?;
        let count: u32 = res.parse_json()?;
        if count > 0 {
            return Ok(count);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn wasm_plugin_that_emits_to_itself_while_mounting_does_not_deadlock()
-> Result<(), Box<dyn Error>> {
    let wasm = common::build_wasm_plugin(
        "crates/nacho-host-local/tests/fixtures/emit-on-mount",
        "nacho_test_emit_on_mount",
        "emit-on-mount",
    )?;
    let loader = Arc::new(WasmtimeLoader::new(tokio::runtime::Handle::current())?);
    let kernel = Kernel::with_loader(loader);

    let id = timeout(LIMIT, kernel.load_bytes(&wasm, Payload::empty()))
        .await
        .map_err(|_| "mount deadlocked: the plugin's own event waited on its own call")??;
    assert_eq!(id, "test.emit-on-mount");

    let count = timeout(LIMIT, received(&kernel))
        .await
        .map_err(|_| "the event emitted during mount was never delivered")??;
    assert_eq!(count, 1);
    Ok(())
}

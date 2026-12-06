use nacho_contracts::tools::InvokeToolRes;
use serde_json::json;

use crate::host::decode;

use super::{FakeHost, call, register};

#[test]
fn invoke_preserves_run_id_when_present_and_omits_when_none() {
    let host = FakeHost::new();
    register(&host, "plugin.run", "code_run", "service.custom_run");
    register(&host, "plugin.plain", "plain_tool", "service.custom");

    let with_run = call(
        &host,
        "invoke",
        json!({ "session_id": "s1", "tool_name": "code_run", "arguments": {} }),
    )
    .unwrap();
    assert_eq!(with_run["run_id"], json!("run_42"));
    let decoded: InvokeToolRes = decode(with_run).unwrap();
    assert_eq!(decoded.run_id.as_deref(), Some("run_42"));

    let without_run = call(
        &host,
        "invoke",
        json!({ "session_id": "s1", "tool_name": "plain_tool", "arguments": {} }),
    )
    .unwrap();
    assert!(without_run.get("run_id").is_none());
    let decoded: InvokeToolRes = decode(without_run).unwrap();
    assert_eq!(decoded.run_id, None);
}

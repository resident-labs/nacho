use std::collections::BTreeMap;

use nacho_contracts::compute::{
    ComputeCapability, ComputePin, ComputePoolPolicy, ComputeTier, PinState, WorkspaceExportRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use serde_json::json;

use super::{
    FailMode, FakeHost, FakeProviderBehavior, make_provider, register_provider, run,
    session_compute,
};
use crate::api;
use crate::host::encode;

fn exported_fixture() -> WorkspaceExportRes {
    let mut files = BTreeMap::new();
    files.insert("src/main.rs".to_owned(), "fn main() {}".to_owned());
    let mut env = BTreeMap::new();
    env.insert("FOO".to_owned(), "bar".to_owned());
    WorkspaceExportRes {
        files,
        deleted_files: vec!["obsolete.txt".to_owned()],
        cwd: Some("/workspace/app".to_owned()),
        env,
    }
}

fn setup_isolate_and_container(host: &FakeHost, ctr_fail_mode: FailMode) {
    let mut iso = make_provider(
        "iso",
        ComputeTier::Isolate,
        vec![ComputeCapability::WorkspaceFiles, ComputeCapability::Shell],
    );
    iso.compatible_targets = vec!["ctr".to_owned()];
    let ctr = make_provider(
        "ctr",
        ComputeTier::Container,
        vec![ComputeCapability::WorkspaceFiles, ComputeCapability::Shell],
    );
    host.set_provider(
        &iso.service,
        FakeProviderBehavior {
            tier: ComputeTier::Isolate,
            fail_mode: FailMode::NeedsContainer,
            generation: Some("iso-gen-1".to_owned()),
            exported: exported_fixture(),
            ..Default::default()
        },
    );
    host.set_provider(
        &ctr.service,
        FakeProviderBehavior {
            tier: ComputeTier::Container,
            fail_mode: ctr_fail_mode,
            generation: Some("ctr-gen-9".to_owned()),
            ..Default::default()
        },
    );
    register_provider(host, iso);
    register_provider(host, ctr);
    let policy = ComputePoolPolicy {
        isolate_first: true,
        tiers: Vec::new(),
    };
    run(api::dispatch(
        host,
        services::COMPUTE,
        "configure_pool",
        encode(&policy).unwrap(),
    ))
    .unwrap();
}

#[test]
fn isolate_to_container_promotion_transfers_dirty_files_and_deletions() {
    let host = FakeHost::default();
    setup_isolate_and_container(&host, FailMode::None);

    let tool_req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "run_command".to_owned(),
        arguments: json!({ "command": "cargo test" }),
    };
    let output = run(api::dispatch(
        &host,
        services::COMPUTE,
        "invoke_tool",
        encode(&tool_req).unwrap(),
    ))
    .unwrap();
    assert_eq!(output["output"], "service.compute.ctr");

    let providers = host.providers.lock().unwrap();
    let imported = providers["service.compute.ctr"].imported.as_ref().unwrap();
    assert_eq!(imported.files.get("src/main.rs").unwrap(), "fn main() {}");
    assert_eq!(imported.deleted_files, vec!["obsolete.txt".to_owned()]);
    assert_eq!(imported.cwd.as_deref(), Some("/workspace/app"));
    assert_eq!(imported.env.get("FOO").unwrap(), "bar");

    let state = session_compute(&host, "s1");
    assert!(matches!(
        state.pin,
        Some(ComputePin {
            state: PinState::Active {
                ref provider_id,
                tier: ComputeTier::Container,
                ref generation,
                ..
            },
            ..
        }) if provider_id == "ctr" && generation.as_deref() == Some("ctr-gen-9")
    ));
}

#[test]
fn mid_promotion_failure_preserves_source_and_resumes_on_next_call() {
    let host = FakeHost::default();
    setup_isolate_and_container(&host, FailMode::Import);
    let req = encode(&InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "run_command".to_owned(),
        arguments: json!({ "command": "cargo test" }),
    })
    .unwrap();

    let err = run(api::dispatch(&host, services::COMPUTE, "invoke_tool", req.clone())).unwrap_err();
    assert_eq!(err.code, "promotion_incomplete");
    assert!(!host.calls().iter().any(|c| c == "service.compute.ctr.invoke_tool"));
    assert!(matches!(
        session_compute(&host, "s1").pin,
        Some(ComputePin {
            state: PinState::Promoting {
                ref source_provider_id,
                ref dest_provider_id,
                ..
            },
            ..
        }) if source_provider_id == "iso" && dest_provider_id == "ctr"
    ));

    host.providers.lock().unwrap().get_mut("service.compute.ctr").unwrap().fail_mode =
        FailMode::None;

    let resumed = run(api::dispatch(&host, services::COMPUTE, "invoke_tool", req)).unwrap();
    assert_eq!(resumed["output"], "service.compute.ctr");
    assert!(host.providers.lock().unwrap()["service.compute.ctr"].imported.is_some());
}

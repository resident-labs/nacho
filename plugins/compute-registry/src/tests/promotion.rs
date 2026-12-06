use std::collections::BTreeMap;

use nacho_contracts::compute::{
    ComputeCapability, ComputeInvokeReq, ComputePin, ComputePoolPolicy, ComputeSessionReq,
    ComputeTier, PinState, RetiredComputeSource, WorkspaceExportRes,
};
use nacho_contracts::exec::RepoHydration;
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
        generation: Some("iso-gen-1".to_owned()),
        hydration: Some(RepoHydration {
            branch: Some("feature/test".to_owned()),
            commit: Some("abc123".to_owned()),
            ..RepoHydration::default()
        }),
    }
}

fn shell_invoke(session_id: &str) -> ComputeInvokeReq {
    ComputeInvokeReq {
        request: InvokeToolReq {
            session_id: session_id.to_owned(),
            tool_name: "run_command".to_owned(),
            arguments: json!({ "command": "cargo test" }),
        },
        min_tier: None,
        required_capabilities: vec![ComputeCapability::Shell],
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

    let output = run(api::dispatch(
        &host,
        services::COMPUTE,
        "invoke_tool",
        encode(&shell_invoke("s1")).unwrap(),
    ))
    .unwrap();
    assert_eq!(output["output"], "service.compute.ctr");

    let providers = host.providers.lock().unwrap();
    let imported = providers["service.compute.ctr"].imported.as_ref().unwrap();
    assert_eq!(imported.files.get("src/main.rs").unwrap(), "fn main() {}");
    assert_eq!(imported.deleted_files, vec!["obsolete.txt".to_owned()]);
    assert_eq!(imported.cwd.as_deref(), Some("/workspace/app"));
    assert_eq!(imported.env.get("FOO").unwrap(), "bar");
    assert_eq!(
        imported.hydration.as_ref().and_then(|h| h.branch.as_deref()),
        Some("feature/test")
    );
    drop(providers);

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
            retired_source: Some(RetiredComputeSource {
                provider_id: ref retired_id,
                service: ref retired_service,
            }),
            ..
        }) if provider_id == "ctr"
            && generation.as_deref() == Some("ctr-gen-9")
            && retired_id == "iso"
            && retired_service == "service.compute.iso"
    ));
}

#[test]
fn mid_promotion_failure_preserves_source_and_resumes_on_next_call() {
    let host = FakeHost::default();
    setup_isolate_and_container(&host, FailMode::Import);
    let req = encode(&shell_invoke("s1")).unwrap();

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

#[test]
fn clear_disposes_retired_source_and_retains_pin_on_failure() {
    let host = FakeHost::default();
    setup_isolate_and_container(&host, FailMode::None);
    run(api::dispatch(
        &host,
        services::COMPUTE,
        "invoke_tool",
        encode(&shell_invoke("s1")).unwrap(),
    ))
    .unwrap();

    host.providers.lock().unwrap().get_mut("service.compute.iso").unwrap().fail_mode =
        FailMode::Clear;
    let clear_req = encode(&ComputeSessionReq {
        session_id: "s1".to_owned(),
    })
    .unwrap();
    let err = run(api::dispatch(&host, services::COMPUTE, "clear", clear_req.clone())).unwrap_err();
    assert_eq!(err.code, "clear_failed");
    assert!(session_compute(&host, "s1").pin.is_some());

    host.providers.lock().unwrap().get_mut("service.compute.iso").unwrap().fail_mode =
        FailMode::None;
    run(api::dispatch(&host, services::COMPUTE, "clear", clear_req)).unwrap();
    assert!(session_compute(&host, "s1").pin.is_none());
    let calls = host.calls();
    assert!(calls.contains(&"service.compute.ctr.clear".to_owned()));
    assert!(calls.contains(&"service.compute.iso.clear".to_owned()));
}

#[test]
fn promotion_rejects_mismatched_source_generation() {
    let host = FakeHost::default();
    setup_isolate_and_container(&host, FailMode::None);
    host.providers
        .lock()
        .unwrap()
        .get_mut("service.compute.iso")
        .unwrap()
        .exported
        .generation = Some("iso-gen-stale".to_owned());

    let err = run(api::dispatch(
        &host,
        services::COMPUTE,
        "invoke_tool",
        encode(&shell_invoke("s1")).unwrap(),
    ))
    .unwrap_err();
    assert_eq!(err.code, "generation_mismatch");
    assert!(host.providers.lock().unwrap()["service.compute.ctr"].imported.is_none());
    assert!(!host.calls().iter().any(|c| c == "service.compute.ctr.invoke_tool"));
}

#[test]
fn promotion_rejects_mismatched_destination_generation_on_resume() {
    let host = FakeHost::default();
    setup_isolate_and_container(&host, FailMode::Import);
    let req = encode(&shell_invoke("s1")).unwrap();

    let err = run(api::dispatch(&host, services::COMPUTE, "invoke_tool", req.clone())).unwrap_err();
    assert_eq!(err.code, "promotion_incomplete");

    {
        let mut providers = host.providers.lock().unwrap();
        let ctr = providers.get_mut("service.compute.ctr").unwrap();
        ctr.fail_mode = FailMode::None;
        ctr.generation = Some("ctr-gen-changed".to_owned());
    }

    let mismatch = run(api::dispatch(&host, services::COMPUTE, "invoke_tool", req)).unwrap_err();
    assert_eq!(mismatch.code, "generation_mismatch");
    assert!(host.providers.lock().unwrap()["service.compute.ctr"].imported.is_none());
    assert!(!host.calls().iter().any(|c| c == "service.compute.ctr.invoke_tool"));
}

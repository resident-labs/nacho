#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::PreModelPayload;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes,
};
use nacho_kernel::PluginInstance;
use serde_json::Value;

use crate::handler;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES};
use crate::native::PromptDiffNativePlugin;

#[derive(Default)]
struct FakeHost {
    storage: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    batch_calls: Mutex<Vec<KvBatchReq>>,
    fail_next_batches: Mutex<usize>,
    inject_on_conflict: Mutex<Option<(String, String, Value)>>,
}

impl FakeHost {
    fn batch_calls(&self) -> Vec<KvBatchReq> {
        self.batch_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let entry = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(req.namespace, req.key))
            .cloned();
        let (value, version) = match entry {
            Some((value, version)) => (Some(value), version),
            None => (None, 0),
        };
        encode(&KvGetRes { value, version })
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let req: KvBatchReq = decode(input)?;
        self.batch_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(req.clone());
        let mut fail_count = self
            .fail_next_batches
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *fail_count > 0 {
            *fail_count -= 1;
            drop(fail_count);
            if let Some((ns, key, val)) = self
                .inject_on_conflict
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            {
                let mut store = self
                    .storage
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let next = store.get(&(ns.clone(), key.clone())).map_or(1, |(_, v)| v + 1);
                store.insert((ns, key), (val, next));
            }
            return encode(&KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts: vec![KvConflict {
                    namespace: "prompt_diff".to_owned(),
                    key: "last/s1".to_owned(),
                    expected_version: 0,
                    actual_version: 1,
                }],
            });
        }
        drop(fail_count);
        self.apply_batch(req)
    }

    fn apply_batch(&self, req: KvBatchReq) -> Result<Value, HostError> {
        let mut store = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut versions = Vec::with_capacity(req.ops.len());
        for op in req.ops {
            let KvBatchOp::Put {
                namespace,
                key,
                value,
                expected_version,
            } = op
            else {
                continue;
            };
            let current_ver = store
                .get(&(namespace.clone(), key.clone()))
                .map_or(0, |(_, v)| *v);
            if let Some(expected) = expected_version
                && expected != current_ver
            {
                return encode(&KvBatchRes {
                    applied: false,
                    versions: Vec::new(),
                    conflicts: vec![KvConflict {
                        namespace,
                        key,
                        expected_version: expected,
                        actual_version: current_ver,
                    }],
                });
            }
            let next_ver = current_ver + 1;
            store.insert((namespace, key), (value, next_ver));
            versions.push(next_ver);
        }
        encode(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn run(host: &FakeHost, head: Option<&str>, current: Option<&str>) -> PreModelPayload {
    let payload = PreModelPayload {
        session_id: "s1".to_owned(),
        turn_id: 1,
        step: 1,
        head_system_prompt: head.map(str::to_owned),
        current_system_prompt: current.map(str::to_owned),
        append: Vec::new(),
    };
    let output = block_on(handler::on_pre_model(host, encode(&payload).unwrap())).unwrap();
    decode(output).unwrap()
}

fn base_prompt(branch: &str, changed: u32) -> String {
    format!(
        "You are Nacho, an autonomous coding agent. Inspect the project before changing it, \
         make surgical changes, and verify your work.\n\n\
         Active project: demo at /work/demo.\n\
         Git branch: {branch}.\n\
         {changed} files changed."
    )
}

#[test]
fn manifest_is_stable() {
    let plugin = PromptDiffNativePlugin::default();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.provides, PROVIDES.to_vec());
    assert_eq!(manifest.requires, REQUIRES.to_vec());
}

#[test]
fn unchanged_prompt_is_noop_without_storage_write() {
    let host = FakeHost::default();
    let prompt = base_prompt("main", 1);
    let out = run(&host, Some(&prompt), Some(&prompt));
    assert!(out.append.is_empty());
    assert!(host.batch_calls().is_empty());
}

#[test]
fn changed_prompt_appends_compact_diff_and_persists_with_cas() {
    let host = FakeHost::default();
    let head = base_prompt("main", 1);
    let current = base_prompt("feat", 2);
    let out = run(&host, Some(&head), Some(&current));
    assert_eq!(out.append.len(), 1);
    let content = &out.append[0].content;
    assert!(content.starts_with("[System context updated]\n"));
    assert!(content.contains("- Git branch: main."));
    assert!(content.contains("+ Git branch: feat."));
    assert!(content.contains("- 1 files changed."));
    assert!(content.contains("+ 2 files changed."));
    let batches = host.batch_calls();
    assert_eq!(batches.len(), 1);
    assert!(matches!(
        &batches[0].ops[0],
        KvBatchOp::Put {
            namespace,
            key,
            expected_version: Some(0),
            ..
        } if namespace == "prompt_diff" && key == "last/s1"
    ));
}

#[test]
fn second_step_unchanged_after_update_is_noop() {
    let host = FakeHost::default();
    let head = base_prompt("main", 1);
    let current = base_prompt("feat", 2);
    let first = run(&host, Some(&head), Some(&current));
    assert_eq!(first.append.len(), 1);
    let second = run(&host, Some(&head), Some(&current));
    assert!(second.append.is_empty());
    assert_eq!(host.batch_calls().len(), 1);
}

#[test]
fn subsequent_change_diffs_against_last_sent_version() {
    let host = FakeHost::default();
    let head = base_prompt("main", 1);
    let step1 = base_prompt("feat", 2);
    let step2 = base_prompt("feat", 5);
    let _ = run(&host, Some(&head), Some(&step1));
    let out = run(&host, Some(&head), Some(&step2));
    assert_eq!(out.append.len(), 1);
    let content = &out.append[0].content;
    assert!(!content.contains("main"));
    assert!(content.contains("- 2 files changed."));
    assert!(content.contains("+ 5 files changed."));
    let batches = host.batch_calls();
    assert_eq!(batches.len(), 2);
    assert!(matches!(
        &batches[1].ops[0],
        KvBatchOp::Put {
            expected_version: Some(1),
            ..
        }
    ));
}

#[test]
fn cas_conflict_retries_and_appends_single_diff() {
    let host = FakeHost::default();
    let head = base_prompt("main", 1);
    let concurrent = base_prompt("feat", 2);
    let current = base_prompt("feat", 3);
    *host
        .fail_next_batches
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = 1;
    *host
        .inject_on_conflict
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some((
        "prompt_diff".to_owned(),
        "last/s1".to_owned(),
        serde_json::json!({ "prompt": concurrent }),
    ));
    let out = run(&host, Some(&head), Some(&current));
    assert_eq!(out.append.len(), 1);
    let content = &out.append[0].content;
    assert!(!content.contains("main"));
    assert!(content.contains("- 2 files changed."));
    assert!(content.contains("+ 3 files changed."));
    assert_eq!(host.batch_calls().len(), 2);
}

#[test]
fn large_diff_falls_back_to_full_current_prompt() {
    let host = FakeHost::default();
    let head = "line one\nline two\nline three\nline four";
    let current = "short new";
    let out = run(&host, Some(head), Some(current));
    assert_eq!(out.append.len(), 1);
    assert_eq!(out.append[0].content, "[System context updated]\nshort new");
}

#[test]
fn missing_current_system_prompt_passes_through_unchanged() {
    let host = FakeHost::default();
    let out = run(&host, Some("head"), None);
    assert!(out.append.is_empty());
    assert!(host.batch_calls().is_empty());
}

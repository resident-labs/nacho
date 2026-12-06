use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::agent::{ResumeReq, RunTurnReq, SteerReq};
use nacho_contracts::compute::ComputeSessionReq;
use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, ListThreadRuntimesRes, METHOD_UNPIN_COMPUTE,
    RegisterRuntimeReq, RuntimeReadiness, RuntimeTarget, SetDefaultRuntimeReq,
    SetThreadRuntimeReq, ThreadRuntimeRes, UnregisterRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq};
use nacho_contracts::topics;
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::{DEFAULT_KEY, ID, LOCAL, NAMESPACE, TARGETS_KEY, THREADS_NAMESPACE};
use crate::store;
use crate::switch_guard;

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::RUNTIMES {
        return Err(unknown(service, method));
    }
    match method {
        "register" => register(host, decode(input)?).await,
        "unregister" => unregister(host, decode(input)?).await,
        "list" => list(host).await,
        "set_default" => set_default(host, decode(input)?).await,
        "get_thread_runtime" => get_thread_runtime(host, decode(input)?).await,
        "set_thread_runtime" => set_thread_runtime(host, decode(input)?).await,
        "list_thread_runtimes" => list_thread_runtimes(host).await,
        _ => dispatch_turns(host, method, input).await,
    }
}

async fn dispatch_turns<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "run_turn" => run_turn(host, decode(input)?).await,
        "resume" => resume(host, decode(input)?).await,
        "steer" => steer(host, decode(input)?).await,
        "cancel_turn" => cancel_turn(host, decode(input)?).await,
        "turn_status" => turn_status(host, decode(input)?).await,
        METHOD_UNPIN_COMPUTE => unpin_compute(host, decode(input)?).await,
        _ => Err(unknown(services::RUNTIMES, method)),
    }
}

async fn register<H: Host>(host: &H, request: RegisterRuntimeReq) -> Result<Value, HostError> {
    if !host.runtime_allowed(&request.target.id) {
        host.note_refused_runtime(&request.target.id);
        return Ok(json!({ "registered": false }));
    }
    let mut targets = load_targets(host).await?;
    targets.insert(request.target.id.clone(), request.target);
    store::put(host, NAMESPACE, TARGETS_KEY, &targets).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn unregister<H: Host>(host: &H, request: UnregisterRuntimeReq) -> Result<Value, HostError> {
    let mut targets = load_targets(host).await?;
    targets.remove(&request.id);
    store::put(host, NAMESPACE, TARGETS_KEY, &targets).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn list<H: Host>(host: &H) -> Result<Value, HostError> {
    let (runtimes, default_runtime_id) = snapshot(host).await?;
    encode(&ListRuntimesRes {
        runtimes,
        default_runtime_id,
    })
}

async fn set_default<H: Host>(host: &H, request: SetDefaultRuntimeReq) -> Result<Value, HostError> {
    if !host.runtime_allowed(&request.runtime_id) {
        return Err(runtime_not_allowed(&request.runtime_id));
    }
    store::put(host, NAMESPACE, DEFAULT_KEY, &request.runtime_id).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn get_thread_runtime<H: Host>(
    host: &H,
    request: GetThreadRuntimeReq,
) -> Result<Value, HostError> {
    let (runtimes, default_id) = snapshot(host).await?;
    let assigned_runtime_id: Option<String> =
        store::get(host, THREADS_NAMESPACE, &request.session_id).await?;
    let runtime_id = effective_thread_runtime_id(&runtimes, &default_id, assigned_runtime_id.as_deref());
    encode(&ThreadRuntimeRes {
        session_id: request.session_id,
        runtime_id,
        assigned_runtime_id,
    })
}

async fn set_thread_runtime<H: Host>(
    host: &H,
    request: SetThreadRuntimeReq,
) -> Result<Value, HostError> {
    if !host.runtime_allowed(&request.runtime_id) {
        return Err(runtime_not_allowed(&request.runtime_id));
    }
    let (runtimes, default_id) = snapshot(host).await?;
    let previous: Option<String> = store::get(host, THREADS_NAMESPACE, &request.session_id).await?;
    let from_runtime_id = previous.as_deref().unwrap_or(default_id.as_str());
    switch_guard::ensure_switch_allowed(
        host,
        &runtimes,
        &request.session_id,
        from_runtime_id,
        &request.runtime_id,
    )
    .await?;
    store::put(
        host,
        THREADS_NAMESPACE,
        &request.session_id,
        &request.runtime_id,
    )
    .await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn list_thread_runtimes<H: Host>(host: &H) -> Result<Value, HostError> {
    let (runtimes, _) = snapshot(host).await?;
    let mut assignments: BTreeMap<String, String> =
        store::list_map(host, THREADS_NAMESPACE).await?;
    assignments.retain(|_, runtime_id| runtimes.iter().any(|target| &target.id == runtime_id));
    encode(&ListThreadRuntimesRes { assignments })
}

async fn run_turn<H: Host>(host: &H, request: RunTurnReq) -> Result<Value, HostError> {
    let target = match request.expected_runtime_id.as_deref() {
        Some(expected) => resolve_strict_target(host, &request.session_id, expected).await?,
        None => {
            let target = resolve_turn_target(host, &request.session_id).await?;
            store::put(host, THREADS_NAMESPACE, &request.session_id, &target.id).await?;
            emit_updated(host).await?;
            target
        }
    };
    forward(host, &target.service, "run_turn", &request).await
}

async fn resume<H: Host>(host: &H, request: ResumeReq) -> Result<Value, HostError> {
    let target = match request.expected_runtime_id.as_deref() {
        Some(expected) => resolve_strict_target(host, &request.session_id, expected).await?,
        None => resolve_turn_target(host, &request.session_id).await?,
    };
    forward(host, &target.service, "resume", &request).await
}

async fn steer<H: Host>(host: &H, request: SteerReq) -> Result<Value, HostError> {
    forward_turn_call(host, &request.session_id, "steer", &request).await
}

async fn cancel_turn<H: Host>(host: &H, request: CancelTurnReq) -> Result<Value, HostError> {
    if let Some(assigned) =
        store::get::<_, String>(host, THREADS_NAMESPACE, &request.session_id).await?
        && let Ok(target) = resolve_exact_active_target(host, &assigned, "runtime_unavailable").await
    {
        return match forward(host, &target.service, "cancel_turn", &request).await {
            Err(error) if error.code == "unknown_method" => {
                forward(host, services::LOOP, "cancel_turn", &request).await
            }
            other => other,
        };
    }
    forward_turn_call(host, &request.session_id, "cancel_turn", &request).await
}

async fn turn_status<H: Host>(host: &H, request: TurnStatusReq) -> Result<Value, HostError> {
    forward_turn_call(host, &request.session_id, "turn_status", &request).await
}

async fn unpin_compute<H: Host>(
    host: &H,
    request: ComputeSessionReq,
) -> Result<Value, HostError> {
    let assigned: Option<String> =
        store::get(host, THREADS_NAMESPACE, &request.session_id).await?;
    let Some(runtime_id) = assigned else {
        return Err(HostError::new(
            "runtime_unbound",
            format!("thread {} has no bound runtime", request.session_id),
        ));
    };
    let target = resolve_exact_active_target(host, &runtime_id, "runtime_unavailable").await?;
    forward(host, &target.service, METHOD_UNPIN_COMPUTE, &request).await
}

async fn forward_turn_call<H, Req>(
    host: &H,
    session_id: &str,
    method: &str,
    request: &Req,
) -> Result<Value, HostError>
where
    H: Host,
    Req: Serialize,
{
    let routed = match target_for_thread(host, session_id).await {
        Ok(target) => forward(host, &target.service, method, request).await,
        Err(error) => Err(error),
    };
    match routed {
        Err(error) if error.code == "unknown_method" || error.code == "no_runtimes" => {
            forward(host, services::LOOP, method, request).await
        }
        other => other,
    }
}

async fn forward<H, Req>(
    host: &H,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<Value, HostError>
where
    H: Host,
    Req: Serialize,
{
    host.call(service, method, encode(request)?).await
}

async fn resolve_strict_target<H: Host>(
    host: &H,
    session_id: &str,
    expected_runtime_id: &str,
) -> Result<RuntimeTarget, HostError> {
    if !host.runtime_allowed(expected_runtime_id) {
        return Err(runtime_not_allowed(expected_runtime_id));
    }
    let assigned: Option<String> = store::get(host, THREADS_NAMESPACE, session_id).await?;
    if assigned.as_deref() != Some(expected_runtime_id) {
        return Err(HostError::new(
            "runtime_assignment_mismatch",
            format!(
                "thread {session_id} is bound to {:?}, expected {expected_runtime_id}",
                assigned.as_deref()
            ),
        ));
    }
    resolve_exact_active_target(host, expected_runtime_id, "runtime_assignment_mismatch").await
}

async fn resolve_exact_active_target<H: Host>(
    host: &H,
    runtime_id: &str,
    unavailable_code: &str,
) -> Result<RuntimeTarget, HostError> {
    let mut targets = load_targets(host).await?;
    let Some(target) = targets.remove(runtime_id) else {
        return Err(HostError::new(
            unavailable_code,
            format!("expected runtime {runtime_id} is not registered"),
        ));
    };
    let Some(active) = active_plugins(host).await else {
        return Err(HostError::new(
            unavailable_code,
            "kernel control status is unavailable or malformed",
        ));
    };
    if !active.contains(&target.plugin_id) {
        return Err(HostError::new(
            unavailable_code,
            format!("expected runtime {runtime_id} is not active"),
        ));
    }
    Ok(target)
}

async fn resolve_turn_target<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<RuntimeTarget, HostError> {
    let (runtimes, default_id) = snapshot(host).await?;
    let assigned: Option<String> = store::get(host, THREADS_NAMESPACE, session_id).await?;
    let target = pick_target(&runtimes, &default_id, assigned.as_deref())?;
    if let Some(prior) = assigned.as_deref()
        && prior != target.id
    {
        switch_guard::ensure_switch_allowed(host, &runtimes, session_id, prior, &target.id).await?;
    } else if assigned.is_none() && target.id != LOCAL {
        switch_guard::ensure_switch_allowed(host, &runtimes, session_id, LOCAL, &target.id).await?;
    }
    Ok(target)
}

async fn target_for_thread<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<RuntimeTarget, HostError> {
    let (runtimes, default_id) = snapshot(host).await?;
    let assigned: Option<String> = store::get(host, THREADS_NAMESPACE, session_id).await?;
    pick_target(&runtimes, &default_id, assigned.as_deref())
}

fn pick_target(
    runtimes: &[RuntimeTarget],
    default_id: &str,
    assigned: Option<&str>,
) -> Result<RuntimeTarget, HostError> {
    if let Some(assigned) = assigned
        && let Some(target) = runtimes.iter().find(|target| target.id == assigned)
    {
        return Ok(target.clone());
    }
    choose_target(runtimes, default_id)
        .cloned()
        .ok_or_else(|| HostError::new("no_runtimes", "no runtime targets are registered"))
}

fn effective_thread_runtime_id(
    runtimes: &[RuntimeTarget],
    default_id: &str,
    assigned: Option<&str>,
) -> String {
    if let Some(assigned) = assigned
        && runtimes.iter().any(|target| target.id == assigned)
    {
        return assigned.to_owned();
    }
    default_id.to_owned()
}

async fn snapshot<H: Host>(host: &H) -> Result<(Vec<RuntimeTarget>, String), HostError> {
    let stored: Option<String> = store::get(host, NAMESPACE, DEFAULT_KEY).await?;
    let mut runtimes: Vec<RuntimeTarget> = filtered_targets(host).await?.into_values().collect();
    runtimes.sort_by(order_target);
    let default_id = effective_default_runtime_id(&runtimes, stored.as_deref());
    Ok((runtimes, default_id))
}

async fn filtered_targets<H: Host>(host: &H) -> Result<BTreeMap<String, RuntimeTarget>, HostError> {
    let targets = load_targets(host).await?;
    let active = active_plugins(host).await;
    Ok(targets
        .into_iter()
        .filter(|(_, target)| {
            host.runtime_allowed(&target.id)
                && active
                    .as_ref()
                    .is_none_or(|plugins| plugins.contains(&target.plugin_id))
        })
        .collect())
}

async fn load_targets<H: Host>(host: &H) -> Result<BTreeMap<String, RuntimeTarget>, HostError> {
    Ok(store::get(host, NAMESPACE, TARGETS_KEY)
        .await?
        .unwrap_or_default())
}

#[derive(Deserialize)]
struct KernelStatusRes {
    plugins: Vec<PluginStatusEntry>,
}

#[derive(Deserialize)]
struct PluginStatusEntry {
    id: String,
    state: Value,
}

async fn active_plugins<H: Host>(host: &H) -> Option<BTreeSet<String>> {
    let status = host
        .call(services::KERNEL_CONTROL, "status", Value::Null)
        .await
        .ok()?;
    let status: KernelStatusRes = serde_json::from_value(status).ok()?;
    Some(
        status
            .plugins
            .into_iter()
            .filter(|entry| entry.state.as_str() == Some("Active"))
            .map(|entry| entry.id)
            .collect(),
    )
}

fn effective_default_runtime_id(runtimes: &[RuntimeTarget], stored: Option<&str>) -> String {
    if let Some(stored) = stored
        && has_runtime(runtimes, stored)
    {
        return stored.to_owned();
    }
    if has_runtime(runtimes, LOCAL) {
        return LOCAL.to_owned();
    }
    match runtimes.first() {
        Some(target) => target.id.clone(),
        None => LOCAL.to_owned(),
    }
}

fn has_runtime(runtimes: &[RuntimeTarget], id: &str) -> bool {
    runtimes.iter().any(|target| target.id == id)
}

fn choose_target<'a>(runtimes: &'a [RuntimeTarget], default_id: &str) -> Option<&'a RuntimeTarget> {
    let default = runtimes.iter().find(|target| target.id == default_id);
    if let Some(target) = default
        && target.readiness == RuntimeReadiness::Ready
    {
        return Some(target);
    }
    runtimes
        .iter()
        .find(|target| target.readiness == RuntimeReadiness::Ready)
        .or(default)
}

fn order_target(left: &RuntimeTarget, right: &RuntimeTarget) -> Ordering {
    right
        .priority
        .cmp(&left.priority)
        .then_with(|| left.id.cmp(&right.id))
}

async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        topics::UI_UPDATED,
        json!({ "kind": "runtimes", "plugin_id": ID }),
    )
    .await
}

fn runtime_not_allowed(runtime_id: &str) -> HostError {
    HostError::new(
        "runtime_not_allowed",
        format!("runtime {runtime_id} is not allowed by runtime-registry policy"),
    )
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}

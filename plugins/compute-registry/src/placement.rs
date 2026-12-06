use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputePin,
    ComputePoolPolicy, ComputePoolTier, ComputeProvider, ComputeTier, PinState, ProviderAdmission,
};
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::Value;

use crate::host::{Host, HostError, call_json};
use crate::promote;
use crate::store;

#[derive(Deserialize)]
struct KernelStatusRes {
    plugins: Vec<PluginStatusEntry>,
}

#[derive(Deserialize)]
struct PluginStatusEntry {
    id: String,
    state: Value,
}

pub(crate) struct CandidateFilter<'a> {
    pub(crate) policy: &'a ComputePoolPolicy,
    pub(crate) pins: &'a BTreeMap<String, ComputePin>,
    pub(crate) req: &'a ComputeEnsureReq,
    pub(crate) override_id: Option<&'a str>,
    pub(crate) allowed_ids: Option<&'a [String]>,
}

pub(crate) async fn active_providers<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, ComputeProvider>, HostError> {
    let providers = store::load_providers(host).await?;
    let Some(active) = active_plugins(host).await else {
        return Ok(providers);
    };
    Ok(providers
        .into_iter()
        .filter(|(_, provider)| active.contains(&provider.plugin_id))
        .collect())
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

pub(crate) fn sorted_providers(
    providers: &BTreeMap<String, ComputeProvider>,
    policy: &ComputePoolPolicy,
    prefer_isolate: bool,
) -> Vec<ComputeProvider> {
    let mut list: Vec<ComputeProvider> = providers.values().cloned().collect();
    list.sort_by(|left, right| order_provider(left, right, policy, prefer_isolate));
    list
}

fn order_provider(
    left: &ComputeProvider,
    right: &ComputeProvider,
    policy: &ComputePoolPolicy,
    prefer_isolate: bool,
) -> Ordering {
    let tier_order = if prefer_isolate {
        left.tier.cmp(&right.tier)
    } else {
        Ordering::Equal
    };
    let left_prio = effective_priority(left, policy);
    let right_prio = effective_priority(right, policy);
    tier_order
        .then_with(|| right_prio.cmp(&left_prio))
        .then_with(|| left.id.cmp(&right.id))
}

fn effective_priority(provider: &ComputeProvider, policy: &ComputePoolPolicy) -> i32 {
    tier_config(policy, &provider.id).map_or(provider.priority, |tier| tier.priority)
}

pub(crate) fn tier_config<'a>(
    policy: &'a ComputePoolPolicy,
    provider_id: &str,
) -> Option<&'a ComputePoolTier> {
    policy
        .tiers
        .iter()
        .find(|tier| tier.provider_id == provider_id)
}

pub(crate) fn has_capabilities(
    actual: &[ComputeCapability],
    required: &[ComputeCapability],
) -> bool {
    required
        .iter()
        .all(|needed| actual.contains(needed))
}

pub(crate) fn count_active_pins(pins: &BTreeMap<String, ComputePin>, provider_id: &str) -> u32 {
    pins.values()
        .filter(|pin| match &pin.state {
            PinState::Active {
                provider_id: id, ..
            } => id == provider_id,
            PinState::Promoting {
                source_provider_id,
                dest_provider_id,
                ..
            } => source_provider_id == provider_id || dest_provider_id == provider_id,
        })
        .count() as u32
}

pub(crate) async fn select_candidate<H: Host>(
    host: &H,
    providers: &BTreeMap<String, ComputeProvider>,
    filter: &CandidateFilter<'_>,
) -> Result<ComputeProvider, HostError> {
    let min_tier = filter.req.min_tier.unwrap_or(ComputeTier::Isolate);
    let prefer_isolate = filter.policy.isolate_first && min_tier == ComputeTier::Isolate;
    let ordered = sorted_providers(providers, filter.policy, prefer_isolate);
    for provider in ordered {
        if is_eligible_static(&provider, filter, min_tier)
            && has_live_capacity(host, &provider, filter.pins).await
        {
            return Ok(provider);
        }
    }
    Err(HostError::new(
        "compute_unavailable",
        "no eligible compute provider is available",
    ))
}

fn is_eligible_static(
    provider: &ComputeProvider,
    filter: &CandidateFilter<'_>,
    min_tier: ComputeTier,
) -> bool {
    if let Some(override_id) = filter.override_id
        && provider.id != override_id
    {
        return false;
    }
    if let Some(allowed) = filter.allowed_ids
        && !allowed.iter().any(|id| id == &provider.id)
    {
        return false;
    }
    if let Some(tier) = tier_config(filter.policy, &provider.id) {
        if !tier.enabled {
            return false;
        }
        if let Some(limit) = tier.max_concurrent
            && count_active_pins(filter.pins, &provider.id) >= limit
        {
            return false;
        }
    }
    provider.tier >= min_tier
        && provider.admission == ProviderAdmission::Open
        && has_capabilities(&provider.capabilities, &filter.req.required_capabilities)
}

async fn has_live_capacity<H: Host>(
    host: &H,
    provider: &ComputeProvider,
    pins: &BTreeMap<String, ComputePin>,
) -> bool {
    let Ok(raw) = host.call(&provider.service, "capacity", Value::Null).await else {
        return false;
    };
    let Ok(capacity) = serde_json::from_value::<ComputeCapacityRes>(raw) else {
        return false;
    };
    if capacity.admission != ProviderAdmission::Open {
        return false;
    }
    let Some(slots) = capacity.available_slots else {
        return true;
    };
    let active_pins = count_active_pins(pins, &provider.id);
    let in_flight = active_pins.saturating_sub(capacity.active_sessions);
    slots.saturating_sub(in_flight) > 0
}

pub(crate) async fn session_capabilities<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Vec<ComputeCapability>, HostError> {
    let providers = active_providers(host).await?;
    let trimmed = session_id.trim();
    if !trimmed.is_empty()
        && let Some(pin) = store::get_pin(host, trimmed).await?
    {
        return Ok(pinned_capabilities(&providers, &pin));
    }
    let policy = store::load_policy(host).await?;
    let pins = store::list_pins(host).await?;
    let override_id = if trimmed.is_empty() {
        None
    } else {
        store::get_override(host, trimmed).await?
    };
    let req = ComputeEnsureReq {
        session_id: trimmed.to_owned(),
        min_tier: None,
        required_capabilities: Vec::new(),
    };
    let filter = CandidateFilter {
        policy: &policy,
        pins: &pins,
        req: &req,
        override_id: override_id.as_deref(),
        allowed_ids: None,
    };
    Ok(select_candidate(host, &providers, &filter)
        .await
        .map_or_else(|_| Vec::new(), |candidate| candidate.capabilities))
}

fn pinned_capabilities(
    providers: &BTreeMap<String, ComputeProvider>,
    pin: &ComputePin,
) -> Vec<ComputeCapability> {
    match &pin.state {
        PinState::Active { provider_id, .. } => providers
            .get(provider_id)
            .filter(|provider| provider.admission != ProviderAdmission::Unavailable)
            .map_or_else(Vec::new, |provider| provider.capabilities.clone()),
        PinState::Promoting {
            source_provider_id,
            dest_provider_id,
            ..
        } => {
            let source_ok = providers
                .get(source_provider_id)
                .is_some_and(|provider| provider.admission != ProviderAdmission::Unavailable);
            if !source_ok {
                return Vec::new();
            }
            providers
                .get(dest_provider_id)
                .filter(|provider| provider.admission != ProviderAdmission::Unavailable)
                .map_or_else(Vec::new, |provider| provider.capabilities.clone())
        }
    }
}

pub(crate) async fn ensure_for_session<H: Host>(
    host: &H,
    req: ComputeEnsureReq,
) -> Result<ComputeEnsureRes, HostError> {
    if let Some(pin) = store::get_pin(host, &req.session_id).await? {
        return ensure_pinned(host, pin, &req).await;
    }
    ensure_new_pin(host, &req).await
}

async fn ensure_pinned<H: Host>(
    host: &H,
    pin: ComputePin,
    req: &ComputeEnsureReq,
) -> Result<ComputeEnsureRes, HostError> {
    match &pin.state {
        PinState::Active {
            provider_id,
            service,
            tier,
            generation,
        } => {
            let providers = active_providers(host).await?;
            let Some(provider) = providers.get(provider_id) else {
                return Err(unavailable(provider_id));
            };
            if provider.admission == ProviderAdmission::Unavailable {
                return Err(unavailable(provider_id));
            }
            let needs_tier = req.min_tier.is_some_and(|min| *tier < min);
            let missing_cap = !has_capabilities(&provider.capabilities, &req.required_capabilities);
            if *tier == ComputeTier::Isolate && (needs_tier || missing_cap) {
                return promote::promote_session(host, &pin, provider, req).await;
            }
            if missing_cap {
                return Err(HostError::new(
                    "compute_unavailable",
                    format!("pinned provider {provider_id} lacks required capabilities"),
                ));
            }
            call_provider_ensure(host, &pin, service, generation.as_deref(), req).await
        }
        PinState::Promoting { .. } => {
            let ensured = promote::resume_promotion(host, &pin).await?;
            if !has_capabilities(&ensured.capabilities, &req.required_capabilities) {
                return Err(HostError::new(
                    "compute_unavailable",
                    format!(
                        "promoted provider {} lacks required capabilities",
                        ensured.provider_id
                    ),
                ));
            }
            Ok(ensured)
        }
    }
}

async fn ensure_new_pin<H: Host>(
    host: &H,
    req: &ComputeEnsureReq,
) -> Result<ComputeEnsureRes, HostError> {
    let pin = {
        let _guard = host.acquire_placement_lock().await;
        if let Some(existing) = store::get_pin(host, &req.session_id).await? {
            return ensure_pinned(host, existing, req).await;
        }
        let providers = active_providers(host).await?;
        let policy = store::load_policy(host).await?;
        let pins = store::list_pins(host).await?;
        let override_id = store::get_override(host, &req.session_id).await?;
        let filter = CandidateFilter {
            policy: &policy,
            pins: &pins,
            req,
            override_id: override_id.as_deref(),
            allowed_ids: None,
        };
        let candidate = select_candidate(host, &providers, &filter).await?;
        let pin = ComputePin {
            session_id: req.session_id.clone(),
            state: PinState::Active {
                provider_id: candidate.id,
                service: candidate.service,
                tier: candidate.tier,
                generation: None,
            },
            retired_source: None,
        };
        store::put_pin(host, &pin).await?;
        pin
    };
    let service = match &pin.state {
        PinState::Active { service, .. } => service.clone(),
        PinState::Promoting { dest_service, .. } => dest_service.clone(),
    };
    call_provider_ensure(host, &pin, &service, None, req).await
}

async fn call_provider_ensure<H: Host>(
    host: &H,
    pin: &ComputePin,
    service: &str,
    previous_generation: Option<&str>,
    req: &ComputeEnsureReq,
) -> Result<ComputeEnsureRes, HostError> {
    let response: ComputeEnsureRes = call_json(host, service, "ensure", req).await?;
    if response.generation.is_some() && response.generation.as_deref() != previous_generation {
        let updated = with_generation(pin, response.generation.clone());
        store::put_pin(host, &updated).await?;
    }
    Ok(bind_pin_identity(pin, response))
}

fn bind_pin_identity(pin: &ComputePin, response: ComputeEnsureRes) -> ComputeEnsureRes {
    match &pin.state {
        PinState::Active {
            provider_id,
            service,
            tier,
            ..
        } => ComputeEnsureRes {
            session_id: pin.session_id.clone(),
            provider_id: provider_id.clone(),
            service: service.clone(),
            tier: *tier,
            ..response
        },
        PinState::Promoting {
            dest_provider_id,
            dest_service,
            ..
        } => ComputeEnsureRes {
            session_id: pin.session_id.clone(),
            provider_id: dest_provider_id.clone(),
            service: dest_service.clone(),
            tier: ComputeTier::Container,
            ..response
        },
    }
}

fn with_generation(pin: &ComputePin, generation: Option<String>) -> ComputePin {
    let mut updated = pin.clone();
    if let PinState::Active {
        generation: ref mut current,
        ..
    } = updated.state
    {
        *current = generation;
    }
    updated
}

fn unavailable(provider_id: &str) -> HostError {
    HostError::new(
        "compute_unavailable",
        format!("pinned compute provider {provider_id} is unavailable"),
    )
}

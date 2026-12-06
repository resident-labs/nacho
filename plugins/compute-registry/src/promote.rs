use nacho_contracts::compute::{
    ComputeEnsureReq, ComputeEnsureRes, ComputePin, ComputeProvider, ComputeSessionReq,
    ComputeTier, PinState, ProviderAdmission, RetiredComputeSource, WorkspaceExportRes,
    WorkspaceImportReq,
};

use crate::host::{Host, HostError, call_json, call_void};
use crate::placement::{self, CandidateFilter};
use crate::store;

pub(crate) async fn promote_session<H: Host>(
    host: &H,
    pin: &ComputePin,
    source: &ComputeProvider,
    req: &ComputeEnsureReq,
) -> Result<ComputeEnsureRes, HostError> {
    if source.tier != ComputeTier::Isolate || source.compatible_targets.is_empty() {
        return Err(HostError::new(
            "compute_unavailable",
            format!("provider {} has no compatible promotion targets", source.id),
        ));
    }
    let source_generation = match &pin.state {
        PinState::Active { generation, .. } => generation.clone(),
        PinState::Promoting { .. } => return resume_promotion(host, pin).await,
    };
    let promoting_pin = {
        let _guard = host.acquire_placement_lock().await;
        let providers = placement::active_providers(host).await?;
        let policy = store::load_policy(host).await?;
        let pins = store::list_pins(host).await?;
        let dest_req = ComputeEnsureReq {
            session_id: req.session_id.clone(),
            min_tier: Some(ComputeTier::Container),
            required_capabilities: req.required_capabilities.clone(),
        };
        let filter = CandidateFilter {
            policy: &policy,
            pins: &pins,
            req: &dest_req,
            override_id: None,
            allowed_ids: Some(&source.compatible_targets),
        };
        let dest = placement::select_candidate(host, &providers, &filter).await?;
        let next = ComputePin {
            session_id: pin.session_id.clone(),
            state: PinState::Promoting {
                source_provider_id: source.id.clone(),
                source_service: source.service.clone(),
                source_generation,
                dest_provider_id: dest.id,
                dest_service: dest.service,
                dest_generation: None,
            },
            retired_source: pin.retired_source.clone(),
        };
        store::put_pin(host, &next).await?;
        next
    };
    complete_promotion(host, &promoting_pin).await
}

pub(crate) async fn resume_promotion<H: Host>(
    host: &H,
    pin: &ComputePin,
) -> Result<ComputeEnsureRes, HostError> {
    complete_promotion(host, pin).await
}

async fn complete_promotion<H: Host>(
    host: &H,
    pin: &ComputePin,
) -> Result<ComputeEnsureRes, HostError> {
    let PinState::Promoting {
        source_provider_id,
        source_service,
        source_generation,
        dest_provider_id,
        dest_service,
        dest_generation,
    } = &pin.state
    else {
        return Err(HostError::new(
            "promotion_incomplete",
            "session is not in promoting state",
        ));
    };
    verify_endpoints_reachable(host, source_provider_id, dest_provider_id).await?;
    let dest_req = ComputeEnsureReq {
        session_id: pin.session_id.clone(),
        min_tier: Some(ComputeTier::Container),
        required_capabilities: Vec::new(),
    };
    let ensured: ComputeEnsureRes = call_json(host, dest_service, "ensure", &dest_req)
        .await
        .map_err(|error| incomplete("destination ensure failed", &error))?;
    let resolved_gen = verify_dest_generation(dest_generation.as_deref(), ensured.generation.as_deref())?;
    if dest_generation.is_none() && resolved_gen.is_some() {
        store::put_pin(host, &with_dest_generation(pin, resolved_gen.clone())).await?;
    }
    transfer_workspace(
        host,
        &pin.session_id,
        source_service,
        source_generation.as_deref(),
        dest_service,
    )
    .await?;
    let active_pin = promoted_active_pin(
        &pin.session_id,
        dest_provider_id,
        dest_service,
        resolved_gen.clone(),
        RetiredComputeSource {
            provider_id: source_provider_id.clone(),
            service: source_service.clone(),
        },
    );
    store::put_pin(host, &active_pin).await?;
    Ok(ComputeEnsureRes {
        session_id: pin.session_id.clone(),
        provider_id: dest_provider_id.clone(),
        service: dest_service.clone(),
        tier: ComputeTier::Container,
        generation: resolved_gen,
        ..ensured
    })
}

fn promoted_active_pin(
    session_id: &str,
    provider_id: &str,
    service: &str,
    generation: Option<String>,
    retired_source: RetiredComputeSource,
) -> ComputePin {
    ComputePin {
        session_id: session_id.to_owned(),
        state: PinState::Active {
            provider_id: provider_id.to_owned(),
            service: service.to_owned(),
            tier: ComputeTier::Container,
            generation,
        },
        retired_source: Some(retired_source),
    }
}

fn verify_dest_generation(
    expected: Option<&str>,
    actual: Option<&str>,
) -> Result<Option<String>, HostError> {
    if let Some(expected) = expected
        && actual != Some(expected)
    {
        return Err(HostError::new(
            "generation_mismatch",
            format!(
                "destination generation changed from {expected} to {}",
                actual.unwrap_or("none")
            ),
        ));
    }
    Ok(actual.or(expected).map(str::to_owned))
}

fn with_dest_generation(pin: &ComputePin, generation: Option<String>) -> ComputePin {
    let mut updated = pin.clone();
    if let PinState::Promoting {
        dest_generation: ref mut current,
        ..
    } = updated.state
    {
        *current = generation;
    }
    updated
}

async fn verify_endpoints_reachable<H: Host>(
    host: &H,
    source_id: &str,
    dest_id: &str,
) -> Result<(), HostError> {
    let providers = placement::active_providers(host).await?;
    let source_ok = providers
        .get(source_id)
        .is_some_and(|provider| provider.admission != ProviderAdmission::Unavailable);
    let dest_ok = providers
        .get(dest_id)
        .is_some_and(|provider| provider.admission != ProviderAdmission::Unavailable);
    if !source_ok || !dest_ok {
        return Err(HostError::new(
            "promotion_incomplete",
            format!("promotion endpoints unavailable ({source_id} -> {dest_id})"),
        ));
    }
    Ok(())
}

async fn transfer_workspace<H: Host>(
    host: &H,
    session_id: &str,
    source_service: &str,
    source_generation: Option<&str>,
    dest_service: &str,
) -> Result<(), HostError> {
    let export_req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    let exported: WorkspaceExportRes =
        call_json(host, source_service, "export_workspace", &export_req)
            .await
            .map_err(|error| incomplete("source export_workspace failed", &error))?;
    if let Some(expected_source) = source_generation
        && exported.generation.as_deref() != Some(expected_source)
    {
        return Err(HostError::new(
            "generation_mismatch",
            format!(
                "source generation changed from {expected_source} to {}",
                exported.generation.as_deref().unwrap_or("none")
            ),
        ));
    }
    let import_req = WorkspaceImportReq {
        session_id: session_id.to_owned(),
        files: exported.files,
        deleted_files: exported.deleted_files,
        cwd: exported.cwd,
        env: exported.env,
        hydration: exported.hydration,
    };
    call_void(host, dest_service, "import_workspace", &import_req)
        .await
        .map_err(|error| incomplete("destination import_workspace failed", &error))
}

fn incomplete(context: &str, error: &HostError) -> HostError {
    HostError::new("promotion_incomplete", format!("{context}: {}", error.message))
}

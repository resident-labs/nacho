use nacho_contracts::compute::{
    ComputeEnsureReq, ComputeEnsureRes, ComputePin, ComputeProvider, ComputeSessionReq,
    ComputeTier, PinState, ProviderAdmission, WorkspaceExportRes, WorkspaceImportReq,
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
            pinned_at_ms: host.now_ms(),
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
        dest_provider_id,
        dest_service,
        dest_generation,
        ..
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
    let resolved_gen = ensured.generation.clone().or_else(|| dest_generation.clone());
    if resolved_gen != *dest_generation {
        store::put_pin(host, &with_dest_generation(pin, resolved_gen.clone())).await?;
    }
    transfer_workspace(host, &pin.session_id, source_service, dest_service).await?;
    let active_pin = ComputePin {
        session_id: pin.session_id.clone(),
        state: PinState::Active {
            provider_id: dest_provider_id.clone(),
            service: dest_service.clone(),
            tier: ComputeTier::Container,
            generation: resolved_gen.clone(),
        },
        pinned_at_ms: host.now_ms(),
    };
    store::put_pin(host, &active_pin).await?;
    Ok(ComputeEnsureRes {
        generation: resolved_gen,
        ..ensured
    })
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
    dest_service: &str,
) -> Result<(), HostError> {
    let export_req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    let exported: WorkspaceExportRes =
        call_json(host, source_service, "export_workspace", &export_req)
            .await
            .map_err(|error| incomplete("source export_workspace failed", &error))?;
    let import_req = WorkspaceImportReq {
        session_id: session_id.to_owned(),
        files: exported.files,
        deleted_files: exported.deleted_files,
        cwd: exported.cwd,
        env: exported.env,
    };
    call_void(host, dest_service, "import_workspace", &import_req)
        .await
        .map_err(|error| incomplete("destination import_workspace failed", &error))
}

fn incomplete(context: &str, error: &HostError) -> HostError {
    HostError::new("promotion_incomplete", format!("{context}: {}", error.message))
}

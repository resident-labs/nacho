use std::collections::BTreeMap;

use nacho_contracts::model_catalog::{CatalogLookupReq, CatalogLookupRes, ModelCapabilities};
use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes};
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json};
use crate::kernel;
use crate::presets;
use crate::reasoning;
use crate::store::{self, ActiveChoice, ProviderConfig};
use crate::vision;

pub(crate) struct LoadedState {
    pub registered: BTreeMap<String, ProviderPreset>,
    pub presets: Vec<ProviderPreset>,
    pub configs: BTreeMap<String, ProviderConfig>,
    pub active_caps: Option<ModelCapabilities>,
    pub active: ActiveChoice,
}

pub(crate) async fn load<H: Host>(host: &H) -> Result<LoadedState, HostError> {
    let visible = kernel::visible(host, store::list_presets(host).await?).await;
    let (stored_active, mut raw_configs) = store::load_all(host).await?;
    let mut registered = BTreeMap::new();
    let mut configs = BTreeMap::new();
    let mut presets = Vec::with_capacity(visible.len());
    for entry in visible {
        let config = raw_configs.remove(&entry.id);
        presets.push(presets::respond(&entry, config.as_ref()));
        configs.insert(entry.id.clone(), config.unwrap_or_default());
        registered.insert(entry.id.clone(), entry);
    }
    let active = choose_active(host, stored_active.as_ref(), &registered, &presets).await;
    let active_caps = lookup_active_caps(host, &presets, &configs, &active).await;
    Ok(LoadedState {
        registered,
        presets,
        configs,
        active_caps,
        active,
    })
}

pub(crate) async fn lookup_catalog_caps<H: Host>(
    host: &H,
    provider_id: &str,
    model: &str,
    base_url: Option<String>,
) -> Option<ModelCapabilities> {
    if provider_id.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    let req = CatalogLookupReq {
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
        base_url,
    };
    call_json::<_, _, CatalogLookupRes>(host, services::MODEL_CATALOG, "lookup", &req)
        .await
        .ok()
        .and_then(|res| res.capabilities)
}

async fn lookup_active_caps<H: Host>(
    host: &H,
    presets: &[ProviderPreset],
    configs: &BTreeMap<String, ProviderConfig>,
    active: &ActiveChoice,
) -> Option<ModelCapabilities> {
    let preset = presets
        .iter()
        .find(|p| p.id == active.provider_id && is_connected(p))?;
    let base_url = configs
        .get(&preset.id)
        .and_then(|cfg| presets::non_empty(cfg.base_url.as_deref()))
        .or_else(|| presets::non_empty(Some(preset.default_base_url.as_str())));
    lookup_catalog_caps(host, &preset.id, &active.model, base_url).await
}

async fn choose_active<H: Host>(
    host: &H,
    stored: Option<&ActiveChoice>,
    registered: &BTreeMap<String, ProviderPreset>,
    presets: &[ProviderPreset],
) -> ActiveChoice {
    let reasoning = stored.and_then(|choice| choice.reasoning_effort);
    if let Some(choice) = stored.filter(|choice| !choice.provider_id.is_empty())
        && let Some(preset) = presets
            .iter()
            .find(|preset| preset.id == choice.provider_id)
        && choice_is_connected(host, choice, registered.get(&preset.id), preset).await
    {
        return choice_for(
            preset,
            Some(&choice.model),
            choice.account_id.clone(),
            reasoning,
        );
    }
    presets
        .iter()
        .find(|preset| is_connected(preset))
        .map(|preset| choice_for(preset, None, None, reasoning))
        .unwrap_or(ActiveChoice {
            provider_id: String::new(),
            model: String::new(),
            account_id: None,
            reasoning_effort: reasoning,
        })
}

async fn choice_is_connected<H: Host>(
    host: &H,
    choice: &ActiveChoice,
    registered: Option<&ProviderPreset>,
    preset: &ProviderPreset,
) -> bool {
    if choice.account_id.is_none() {
        return is_connected(preset);
    }
    let Some(base) = registered else {
        return false;
    };
    let config = store::load_config(host, &choice.provider_id, choice.account_id.as_deref())
        .await
        .ok()
        .flatten();
    presets::key_source(base, config.as_ref()) != KeySource::Missing
}

fn is_connected(preset: &ProviderPreset) -> bool {
    preset.key_source != KeySource::Missing
}

fn choice_for(
    preset: &ProviderPreset,
    requested: Option<&str>,
    account_id: Option<String>,
    reasoning_effort: Option<nacho_contracts::llm::ReasoningEffort>,
) -> ActiveChoice {
    let model = requested
        .and_then(|model| presets::non_empty(Some(model)))
        .or_else(|| preset.models.first().cloned())
        .unwrap_or_default();
    ActiveChoice {
        provider_id: preset.id.clone(),
        model,
        account_id,
        reasoning_effort,
    }
}

pub(crate) fn build(loaded: &LoadedState) -> ProviderStateRes {
    let mut providers = loaded.presets.clone();
    let active_model = active_model(loaded);
    ensure_active_model(&mut providers, &loaded.active.provider_id, &active_model);
    let active_preset = providers
        .iter()
        .find(|preset| preset.id == loaded.active.provider_id);
    let ready = active_preset
        .map(|preset| is_connected(preset) && !active_model.is_empty())
        .unwrap_or(false);
    let catalog_reasoning = loaded.active_caps.as_ref().and_then(|caps| caps.reasoning);
    let active_reasoning_levels = if ready {
        active_preset
            .map(|preset| {
                let cfg = loaded.configs.get(&preset.id);
                reasoning::levels_for(preset, cfg, catalog_reasoning, &active_model)
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let active_reasoning_effort =
        reasoning::clamp(loaded.active.reasoning_effort, &active_reasoning_levels);
    let catalog_vision = loaded.active_caps.as_ref().and_then(|caps| caps.vision);
    let active_supports_vision = ready
        && active_preset.is_some_and(|preset| {
            let cfg = loaded.configs.get(&preset.id);
            vision::supports_vision(preset, cfg, catalog_vision, &active_model)
        });
    ProviderStateRes {
        providers,
        active_provider_id: loaded.active.provider_id.clone(),
        active_model,
        active_account_id: loaded.active.account_id.clone(),
        active_reasoning_effort,
        active_reasoning_levels,
        active_supports_vision,
        ready,
    }
}

fn active_model(loaded: &LoadedState) -> String {
    if let Some(model) = presets::non_empty(Some(loaded.active.model.as_str())) {
        return model;
    }
    loaded
        .presets
        .iter()
        .find(|preset| preset.id == loaded.active.provider_id)
        .map(presets::first_model)
        .unwrap_or_default()
}

fn ensure_active_model(providers: &mut [ProviderPreset], provider_id: &str, model: &str) {
    if model.is_empty() {
        return;
    }
    if let Some(preset) = providers.iter_mut().find(|preset| preset.id == provider_id)
        && is_connected(preset)
        && !preset.models.iter().any(|known| known == model)
    {
        preset.models.push(model.to_owned());
    }
}

pub(crate) fn find<'a>(
    loaded: &'a LoadedState,
    provider_id: &str,
) -> Option<&'a ProviderPreset> {
    loaded
        .presets
        .iter()
        .find(|preset| preset.id == provider_id)
}

pub(crate) fn find_registered<'a>(
    loaded: &'a LoadedState,
    provider_id: &str,
) -> Option<&'a ProviderPreset> {
    loaded.registered.get(provider_id)
}
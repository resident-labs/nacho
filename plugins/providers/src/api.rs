use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, ModelConfig, ReasoningEffort};
use nacho_contracts::model_catalog::{
    CatalogProviderRef, CatalogRefreshReq, CatalogRefreshRes, ModelCapabilities,
};
use nacho_contracts::providers::{
    KeySource, ProviderErrorKind, ProviderPreset, ProviderStateRes, RegisterProviderReq,
    ResolveModelReq, ResolveModelRes, SaveProviderReq, SelectModelReq, SetReasoningReq,
    TestProviderReq, TestProviderRes, UnregisterProviderReq, non_default_account_id,
};
use nacho_contracts::services;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::models_fetch;
use crate::presets;
use crate::reasoning;
use crate::state::{self, LoadedState};
use crate::store::{self, ActiveChoice, ProviderConfig};
use crate::vision;

#[derive(Debug, Deserialize)]
struct ProviderKeyReq {
    provider_id: String,
    #[serde(default)]
    account_id: Option<String>,
}

pub(crate) async fn mount<H: Host>(_host: &H) -> Result<(), HostError> {
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "get_state" => encode(&reload(host).await?),
        "register_provider" => register_provider(host, decode(input)?).await,
        "unregister_provider" => unregister_provider(host, decode(input)?).await,
        "save_provider" => encode(&save_provider(host, decode(input)?).await?),
        "select_model" | "set_model" => encode(&select_model(host, decode(input)?).await?),
        "set_reasoning" => encode(&set_reasoning(host, decode(input)?).await?),
        "resolve_model" => encode(&resolve_model(host, input).await?),
        "test_provider" => encode(&test_provider(host, decode(input)?).await?),
        "refresh_models" => encode(&refresh_models(host, decode(input)?, true).await?),
        "sync_models" => encode(&refresh_models(host, decode(input)?, false).await?),
        "clear_key" | "clear_provider_key" => {
            encode(&clear_key(host, decode(input)?).await?)
        }
        "ui_action" => encode(&ui_action(host, decode(input)?).await?),
        _ => Err(unknown(service, method)),
    }
}

async fn register_provider<H: Host>(
    host: &H,
    request: RegisterProviderReq,
) -> Result<Value, HostError> {
    let preset = request.preset;
    if preset.id.trim().is_empty() || preset.protocol.trim().is_empty() {
        return Err(HostError::new(
            "invalid_provider",
            "provider id and protocol are required",
        ));
    }
    store::save_preset(host, &preset).await?;
    emit(host).await?;
    Ok(Value::Null)
}

async fn unregister_provider<H: Host>(
    host: &H,
    request: UnregisterProviderReq,
) -> Result<Value, HostError> {
    store::delete_preset(host, &request.id).await?;
    emit(host).await?;
    Ok(Value::Null)
}

async fn save_provider<H: Host>(
    host: &H,
    request: SaveProviderReq,
) -> Result<ProviderStateRes, HostError> {
    let loaded = state::load(host).await?;
    let preset = required_registered(&loaded, &request.provider_id)?;
    let account_id = non_default_account_id(request.account_id.as_deref());
    let mut config = store::load_config(host, &preset.id, account_id.as_deref())
        .await?
        .unwrap_or_default();
    apply_secret(&mut config, request.api_key);
    apply_url(&mut config, request.base_url);
    if preset.requires_key && presets::stored_key(Some(&config)).is_none() {
        return Err(HostError::new(
            "missing_key",
            format!("Enter an API key to connect {}.", preset.label),
        ));
    }
    let _ = sync_provider_models(host, preset, &mut config, true).await;
    if !preset.requires_key && config.fetched_models.is_empty() && preset.models.is_empty() {
        return Err(HostError::new(
            "unreachable",
            format!(
                "Could not reach {} at {}.",
                preset.label,
                base_url(preset, Some(&config))
            ),
        ));
    }
    config.connected = true;
    let model = choose_model(preset, &mut config, request.model.as_deref());
    store::save_config(host, &preset.id, account_id.as_deref(), &config).await?;
    store::save_active(
        host,
        &ActiveChoice {
            provider_id: preset.id.clone(),
            model,
            account_id,
            reasoning_effort: loaded.active.reasoning_effort,
        },
    )
    .await?;
    emit(host).await?;
    reload(host).await
}

async fn refresh_models<H: Host>(
    host: &H,
    request: ProviderKeyReq,
    force: bool,
) -> Result<ProviderStateRes, HostError> {
    let loaded = state::load(host).await?;
    let preset = required_registered(&loaded, &request.provider_id)?;
    let account_id = non_default_account_id(request.account_id.as_deref());
    let mut config = store::load_config(host, &preset.id, account_id.as_deref())
        .await?
        .unwrap_or_default();
    if presets::key_source(preset, Some(&config)) == KeySource::Missing {
        return reload(host).await;
    }
    if force || !config.models_synced {
        let changed = sync_provider_models(host, preset, &mut config, force).await;
        store::save_config(host, &preset.id, account_id.as_deref(), &config).await?;
        refresh_catalog(host, &loaded, force).await;
        migrate_stale_active(
            host,
            &preset.id,
            account_id.as_deref(),
            &config.fetched_models,
        )
        .await?;
        if changed || force {
            emit(host).await?;
        }
    }
    reload(host).await
}

async fn refresh_catalog<H: Host>(host: &H, loaded: &LoadedState, force: bool) {
    let providers = loaded
        .presets
        .iter()
        .map(|preset| CatalogProviderRef {
            id: preset.id.clone(),
            base_url: base_url(preset, loaded.configs.get(&preset.id)),
        })
        .collect();
    let req = CatalogRefreshReq { providers, force };
    let _ = crate::host::call_json::<_, _, CatalogRefreshRes>(
        host,
        services::MODEL_CATALOG,
        "refresh",
        &req,
    )
    .await;
}

async fn migrate_stale_active<H: Host>(
    host: &H,
    provider_id: &str,
    account_id: Option<&str>,
    live_models: &[String],
) -> Result<(), HostError> {
    let Some(first) = live_models.first() else {
        return Ok(());
    };
    let Some(active) = store::load_active(host).await? else {
        return Ok(());
    };
    if active.provider_id == provider_id
        && active.account_id.as_deref() == account_id
        && !live_models.iter().any(|known| known == &active.model)
    {
        store::save_active(
            host,
            &ActiveChoice {
                provider_id: provider_id.to_owned(),
                model: first.clone(),
                account_id: active.account_id,
                reasoning_effort: active.reasoning_effort,
            },
        )
        .await?;
    }
    Ok(())
}

async fn sync_provider_models<H: Host>(
    host: &H,
    preset: &ProviderPreset,
    config: &mut ProviderConfig,
    force: bool,
) -> bool {
    if !force && config.models_synced {
        return false;
    }
    config.models_synced = true;
    if let Some(fetched) = models_fetch::fetch_live_models(host, preset, config).await
        && !fetched.models.is_empty()
    {
        let changed = config.fetched_models != fetched.models
            || config.fetched_reasoning != fetched.reasoning
            || config.fetched_vision != fetched.vision;
        config.fetched_models = fetched.models;
        config.fetched_reasoning = fetched.reasoning;
        config.fetched_vision = fetched.vision;
        return changed;
    }
    false
}

async fn select_model<H: Host>(
    host: &H,
    request: SelectModelReq,
) -> Result<ProviderStateRes, HostError> {
    let loaded = state::load(host).await?;
    let preset = required(&loaded, &request.provider_id)?;
    let account_id = non_default_account_id(request.account_id.as_deref());
    let account_config = load_account_config(host, &loaded, &preset.id, account_id.as_deref()).await?;
    let registered = required_registered(&loaded, &preset.id)?;
    if presets::key_source(registered, account_config.as_ref()) == KeySource::Missing {
        return Err(HostError::new(
            "not_connected",
            format!("Connect {} before selecting a model.", preset.label),
        ));
    }
    let model = presets::non_empty(Some(request.model.as_str()))
        .ok_or_else(|| HostError::new("invalid_model", "model must not be empty"))?;
    remember_model(host, preset, account_id.as_deref(), &model).await?;
    store::save_active(
        host,
        &ActiveChoice {
            provider_id: preset.id.clone(),
            model,
            account_id,
            reasoning_effort: request.reasoning_effort.or(loaded.active.reasoning_effort),
        },
    )
    .await?;
    emit(host).await?;
    reload(host).await
}

async fn set_reasoning<H: Host>(
    host: &H,
    request: SetReasoningReq,
) -> Result<ProviderStateRes, HostError> {
    let loaded = state::load(host).await?;
    let built = state::build(&loaded);
    if let Some(effort) = request.reasoning_effort
        && !built.active_reasoning_levels.contains(&effort)
    {
        return Err(HostError::new(
            "unsupported_reasoning",
            format!("{} does not support that reasoning level.", built.active_model),
        ));
    }
    store::save_active(
        host,
        &ActiveChoice {
            provider_id: loaded.active.provider_id,
            model: loaded.active.model,
            account_id: loaded.active.account_id,
            reasoning_effort: request.reasoning_effort,
        },
    )
    .await?;
    emit(host).await?;
    reload(host).await
}

async fn resolve_model<H: Host>(host: &H, input: Value) -> Result<ResolveModelRes, HostError> {
    let override_req = serde_json::from_value::<ResolveModelReq>(input).unwrap_or_default();
    let loaded = state::load(host).await?;
    let built = state::build(&loaded);
    let reasoning_effort = override_req
        .reasoning_effort
        .or(built.active_reasoning_effort);
    let target_provider = override_req
        .provider_id
        .as_deref()
        .and_then(|id| presets::non_empty(Some(id)))
        .unwrap_or_else(|| built.active_provider_id.clone());
    let Some(preset) = state::find(&loaded, &target_provider) else {
        return Ok(unready_resolve(
            override_req.model.unwrap_or(built.active_model),
            reasoning_effort,
        ));
    };
    let account_id = resolve_account_id(&override_req, &loaded, &preset.id);
    let account_config =
        load_account_config(host, &loaded, &preset.id, account_id.as_deref()).await?;
    let model = target_model(
        preset,
        account_config.as_ref(),
        override_req.model.as_deref(),
        account_id.as_deref(),
        &loaded,
    );
    let mut config = model_config(
        preset,
        account_config.as_ref(),
        &model,
        account_id,
        reasoning_effort,
    );
    let catalog_caps = resolve_catalog_caps(host, &loaded, &built, &preset.id, &config).await;
    let supported = reasoning::levels_for(
        preset,
        account_config.as_ref(),
        catalog_caps.as_ref().and_then(|caps| caps.reasoning),
        &model,
    );
    config.reasoning_effort = reasoning::clamp(reasoning_effort, &supported);
    let supports_vision = vision::supports_vision(
        preset,
        account_config.as_ref(),
        catalog_caps.as_ref().and_then(|caps| caps.vision),
        &model,
    );
    let registered = state::find_registered(&loaded, &preset.id).unwrap_or(preset);
    let key_src = presets::key_source(registered, account_config.as_ref());
    let ready = key_src != KeySource::Missing && !model.is_empty();
    Ok(ResolveModelRes {
        config,
        provider_label: preset.label.clone(),
        supports_vision,
        context_window: catalog_caps.as_ref().and_then(|caps| caps.context_window),
        ready,
    })
}

fn resolve_account_id(
    override_req: &ResolveModelReq,
    loaded: &LoadedState,
    provider_id: &str,
) -> Option<String> {
    if override_req.account_id.is_some() {
        return non_default_account_id(override_req.account_id.as_deref());
    }
    if provider_id == loaded.active.provider_id {
        return loaded.active.account_id.clone();
    }
    None
}

async fn load_account_config<H: Host>(
    host: &H,
    loaded: &LoadedState,
    provider_id: &str,
    account_id: Option<&str>,
) -> Result<Option<ProviderConfig>, HostError> {
    if account_id.is_none() {
        return Ok(loaded.configs.get(provider_id).cloned());
    }
    store::load_config(host, provider_id, account_id).await
}

fn unready_resolve(model: String, reasoning_effort: Option<ReasoningEffort>) -> ResolveModelRes {
    ResolveModelRes {
        config: ModelConfig {
            provider: String::new(),
            model,
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort,
            account_id: None,
        },
        provider_label: String::new(),
        supports_vision: false,
        context_window: None,
        ready: false,
    }
}

async fn resolve_catalog_caps<H: Host>(
    host: &H,
    loaded: &LoadedState,
    built: &ProviderStateRes,
    provider_id: &str,
    config: &ModelConfig,
) -> Option<ModelCapabilities> {
    if provider_id == built.active_provider_id
        && config.account_id == built.active_account_id
        && config.model == built.active_model
    {
        return loaded.active_caps.clone();
    }
    state::lookup_catalog_caps(host, provider_id, &config.model, config.base_url.clone()).await
}

async fn test_provider<H: Host>(
    host: &H,
    request: TestProviderReq,
) -> Result<TestProviderRes, HostError> {
    let loaded = state::load(host).await?;
    let Some(preset) = state::find(&loaded, &request.provider_id) else {
        return Ok(failed_test(
            format!("Unknown provider {}", request.provider_id),
            None,
        ));
    };
    let account_id = non_default_account_id(request.account_id.as_deref());
    let account_config =
        load_account_config(host, &loaded, &preset.id, account_id.as_deref()).await?;
    let model = target_model(
        preset,
        account_config.as_ref(),
        request.model.as_deref(),
        account_id.as_deref(),
        &loaded,
    );
    let mut config = model_config(
        preset,
        account_config.as_ref(),
        &model,
        account_id,
        loaded.active.reasoning_effort,
    );
    if preset.requires_key && config.api_key.is_none() {
        return Ok(failed_test(
            format!("Missing API key for {}", preset.label),
            None,
        ));
    }
    config.max_tokens = Some(8);
    config.reasoning_effort = None;
    match probe_completion(host, config).await {
        Ok(()) => Ok(TestProviderRes {
            ok: true,
            message: format!("Connected — {model}"),
            error_kind: None,
        }),
        Err(error) => Ok(failed_test(
            error.message,
            ProviderErrorKind::from_error_code(&error.code),
        )),
    }
}

async fn ui_action<H: Host>(
    host: &H,
    request: UiActionReq,
) -> Result<UiActionRes, HostError> {
    match request.action_id.as_str() {
        "select_model" | "set_model" => select_action(host, request.payload).await,
        "set_reasoning" => reasoning_action(host, request.payload).await,
        "save_provider" => save_action(host, request.payload).await,
        "test_provider" => test_action(host, request.payload).await,
        "refresh_models" => refresh_action(host, request.payload).await,
        "clear_key" | "clear_provider_key" => clear_action(host, request.payload).await,
        other => Ok(failed_action(format!("unsupported action {other}"))),
    }
}

async fn select_action<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    match decode::<SelectModelReq>(payload) {
        Ok(request) => match select_model(host, request).await {
            Ok(state) => state_action("model selected", &state),
            Err(error) => Ok(failed_action(error.message)),
        },
        Err(error) => Ok(failed_action(error.message)),
    }
}

async fn reasoning_action<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    match decode::<SetReasoningReq>(payload) {
        Ok(request) => match set_reasoning(host, request).await {
            Ok(state) => state_action("reasoning updated", &state),
            Err(error) => Ok(failed_action(error.message)),
        },
        Err(error) => Ok(failed_action(error.message)),
    }
}

async fn save_action<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    match decode::<SaveProviderReq>(payload) {
        Ok(request) => match save_provider(host, request).await {
            Ok(state) => state_action("provider saved", &state),
            Err(error) => Ok(failed_action(error.message)),
        },
        Err(error) => Ok(failed_action(error.message)),
    }
}

async fn test_action<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    match decode::<TestProviderReq>(payload) {
        Ok(request) => match test_provider(host, request).await {
            Ok(result) => Ok(UiActionRes {
                ok: result.ok,
                message: Some(result.message.clone()),
                data: encode(&result)?,
            }),
            Err(error) => Ok(failed_action(error.message)),
        },
        Err(error) => Ok(failed_action(error.message)),
    }
}

async fn refresh_action<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    match decode::<ProviderKeyReq>(payload) {
        Ok(request) => match refresh_models(host, request, true).await {
            Ok(state) => state_action("models refreshed", &state),
            Err(error) => Ok(failed_action(error.message)),
        },
        Err(error) => Ok(failed_action(error.message)),
    }
}

async fn clear_action<H: Host>(host: &H, payload: Value) -> Result<UiActionRes, HostError> {
    match decode::<ProviderKeyReq>(payload) {
        Ok(request) => match clear_key(host, request).await {
            Ok(state) => state_action("key cleared", &state),
            Err(error) => Ok(failed_action(error.message)),
        },
        Err(error) => Ok(failed_action(error.message)),
    }
}

async fn clear_key<H: Host>(
    host: &H,
    request: ProviderKeyReq,
) -> Result<ProviderStateRes, HostError> {
    let loaded = state::load(host).await?;
    let preset = required(&loaded, &request.provider_id)?;
    let account_id = non_default_account_id(request.account_id.as_deref());
    let mut config = store::load_config(host, &preset.id, account_id.as_deref())
        .await?
        .unwrap_or_default();
    config.api_key = None;
    config.connected = false;
    config.fetched_models.clear();
    config.models_synced = false;
    config.custom_model = None;
    store::save_config(host, &preset.id, account_id.as_deref(), &config).await?;
    if loaded.active.provider_id == preset.id && loaded.active.account_id == account_id {
        let fallback = next_connected_choice(&loaded, &preset.id, account_id.is_some());
        store::save_active(host, &fallback).await?;
    }
    emit(host).await?;
    reload(host).await
}

fn next_connected_choice(
    loaded: &LoadedState,
    cleared_provider: &str,
    cleared_non_default: bool,
) -> ActiveChoice {
    let same_provider_default = loaded.presets.iter().find(|preset| {
        cleared_non_default
            && preset.id == cleared_provider
            && preset.key_source != KeySource::Missing
    });
    same_provider_default
        .or_else(|| {
            loaded.presets.iter().find(|preset| {
                preset.id != cleared_provider && preset.key_source != KeySource::Missing
            })
        })
        .map(|preset| ActiveChoice {
            provider_id: preset.id.clone(),
            model: presets::first_model(preset),
            account_id: None,
            reasoning_effort: loaded.active.reasoning_effort,
        })
        .unwrap_or_default()
}

async fn remember_model<H: Host>(
    host: &H,
    preset: &ProviderPreset,
    account_id: Option<&str>,
    model: &str,
) -> Result<(), HostError> {
    if preset.models.iter().any(|known| known == model) {
        return Ok(());
    }
    let mut config = store::load_config(host, &preset.id, account_id)
        .await?
        .unwrap_or_default();
    if config.custom_model.as_deref() != Some(model) {
        config.custom_model = Some(model.to_owned());
        store::save_config(host, &preset.id, account_id, &config).await?;
    }
    Ok(())
}

fn choose_model(
    preset: &ProviderPreset,
    config: &mut ProviderConfig,
    requested: Option<&str>,
) -> String {
    let available = if config.fetched_models.is_empty() {
        &preset.models
    } else {
        &config.fetched_models
    };
    let model = requested
        .and_then(|model| presets::non_empty(Some(model)))
        .or_else(|| presets::non_empty(config.custom_model.as_deref()))
        .or_else(|| available.first().cloned())
        .unwrap_or_else(|| presets::first_model(preset));
    if !available.iter().any(|known| known == &model)
        && config.custom_model.as_deref() != Some(model.as_str())
    {
        config.custom_model = Some(model.clone());
    }
    model
}

fn apply_secret(config: &mut ProviderConfig, api_key: Option<String>) {
    if let Some(key) = presets::non_empty(api_key.as_deref()) {
        config.api_key = Some(key);
    }
}

fn apply_url(config: &mut ProviderConfig, base_url: Option<String>) {
    if let Some(url) = presets::non_empty(base_url.as_deref()) {
        config.base_url = Some(url);
    }
}

fn model_config(
    preset: &ProviderPreset,
    config: Option<&ProviderConfig>,
    model: &str,
    account_id: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
) -> ModelConfig {
    ModelConfig {
        provider: preset.protocol.clone(),
        model: model.to_owned(),
        base_url: Some(base_url(preset, config)),
        api_key: presets::stored_key(config).map(str::to_owned),
        max_tokens: None,
        reasoning_effort,
        account_id,
    }
}

fn base_url(preset: &ProviderPreset, config: Option<&ProviderConfig>) -> String {
    config
        .and_then(|config| presets::non_empty(config.base_url.as_deref()))
        .unwrap_or_else(|| preset.default_base_url.clone())
}

fn target_model(
    preset: &ProviderPreset,
    config: Option<&ProviderConfig>,
    requested: Option<&str>,
    account_id: Option<&str>,
    loaded: &LoadedState,
) -> String {
    if let Some(model) = presets::non_empty(requested) {
        return model;
    }
    if loaded.active.provider_id == preset.id
        && loaded.active.account_id.as_deref() == account_id
        && let Some(model) = presets::non_empty(Some(&loaded.active.model))
    {
        return model;
    }
    if account_id.is_none() {
        return presets::first_model(preset);
    }
    let registered = state::find_registered(loaded, &preset.id).unwrap_or(preset);
    presets::models(registered, config)
        .into_iter()
        .next()
        .unwrap_or_default()
}

async fn probe_completion<H: Host>(host: &H, config: ModelConfig) -> Result<(), HostError> {
    let request = CompleteReq {
        config,
        messages: vec![ChatMessage {
            role: "user".to_owned(),
            content: "Say OK".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let value = host
        .call(services::LLM, "complete", encode(&request)?)
        .await?;
    let _response: CompleteRes = decode(value)?;
    Ok(())
}

fn required<'a>(
    loaded: &'a LoadedState,
    provider_id: &str,
) -> Result<&'a ProviderPreset, HostError> {
    state::find(loaded, provider_id)
        .ok_or_else(|| HostError::new("unknown_provider", format!("unknown provider {provider_id}")))
}

fn required_registered<'a>(
    loaded: &'a LoadedState,
    provider_id: &str,
) -> Result<&'a ProviderPreset, HostError> {
    state::find_registered(loaded, provider_id)
        .ok_or_else(|| HostError::new("unknown_provider", format!("unknown provider {provider_id}")))
}

async fn reload<H: Host>(host: &H) -> Result<ProviderStateRes, HostError> {
    let loaded = state::load(host).await?;
    Ok(state::build(&loaded))
}

fn failed_test(message: String, error_kind: Option<ProviderErrorKind>) -> TestProviderRes {
    TestProviderRes {
        ok: false,
        message,
        error_kind,
    }
}

fn state_action(message: &str, state: &ProviderStateRes) -> Result<UiActionRes, HostError> {
    Ok(UiActionRes {
        ok: true,
        message: Some(message.to_owned()),
        data: encode(state)?,
    })
}

fn failed_action(message: String) -> UiActionRes {
    UiActionRes {
        ok: false,
        message: Some(message),
        data: Value::Null,
    }
}

async fn emit<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(topics::UI_UPDATED, json!({ "kind": "providers" }))
        .await
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}

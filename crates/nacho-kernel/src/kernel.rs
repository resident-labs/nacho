use std::collections::HashMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::context::Context;
use crate::plugin::{PluginInstance, PluginLoader};
use crate::scope::{DisposeFn, ScopeId, ScopeTree};
use crate::types::{Handle, InterceptOutcome, KernelError, Manifest, Payload, PluginId, PluginState};

struct ServiceEntry {
    handle: Handle,
    owner: PluginId,
    instance: Arc<dyn PluginInstance>,
}

struct SubscriptionEntry {
    handle: Handle,
    instance: Arc<dyn PluginInstance>,
}

struct InterceptorEntry {
    handle: Handle,
    priority: i32,
    instance: Arc<dyn PluginInstance>,
}

struct PluginSlot {
    manifest: Manifest,
    instance: Arc<dyn PluginInstance>,
    config: Payload,
    state: PluginState,
    active_scope: Option<ScopeId>,
}

struct PreviousPlugin {
    manifest: Manifest,
    instance: Arc<dyn PluginInstance>,
    config: Payload,
    was_active: bool,
}

struct SlotSpec {
    manifest: Manifest,
    instance: Arc<dyn PluginInstance>,
    config: Payload,
    should_activate: bool,
}

struct Registry {
    scopes: ScopeTree,
    plugins: HashMap<PluginId, PluginSlot>,
    services: HashMap<String, ServiceEntry>,
    subscriptions: HashMap<String, Vec<SubscriptionEntry>>,
    interceptors: HashMap<String, Vec<InterceptorEntry>>,
}

impl Registry {
    fn new() -> Self {
        Self {
            scopes: ScopeTree::new(),
            plugins: HashMap::new(),
            services: HashMap::new(),
            subscriptions: HashMap::new(),
            interceptors: HashMap::new(),
        }
    }

    fn missing_requires(&self, manifest: &Manifest) -> Vec<String> {
        manifest
            .requires
            .iter()
            .filter(|req| !self.services.contains_key(req.as_str()))
            .cloned()
            .collect()
    }
}

pub(crate) struct KernelInner {
    reg: RwLock<Registry>,
    loader: Option<Arc<dyn PluginLoader>>,
}

impl KernelInner {
    fn read_reg(&self) -> RwLockReadGuard<'_, Registry> {
        self.reg.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_reg(&self) -> RwLockWriteGuard<'_, Registry> {
        self.reg.write().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn fork_scope(&self, parent: ScopeId) -> Result<ScopeId, KernelError> {
        self.write_reg().scopes.fork(parent)
    }

    pub(crate) fn track_custom_disposable(
        &self,
        scope: ScopeId,
        cleanup: DisposeFn,
    ) -> Result<Handle, KernelError> {
        let mut reg = self.write_reg();
        let handle = reg.scopes.alloc_handle();
        reg.scopes.track(scope, handle, cleanup)
    }

    pub(crate) fn provide_service(
        self: &Arc<Self>,
        scope: ScopeId,
        owner: &str,
        service: String,
        instance: Arc<dyn PluginInstance>,
    ) -> Result<Handle, KernelError> {
        let mut reg = self.write_reg();
        if let Some(existing) = reg.services.get(&service) {
            return Err(KernelError::ServiceAlreadyProvided(
                service,
                existing.owner.clone(),
            ));
        }
        let handle = reg.scopes.alloc_handle();
        let service_key = service.clone();
        let weak_inner = Arc::downgrade(self);
        reg.scopes.track(
            scope,
            handle,
            Box::new(move || {
                if let Some(inner) = weak_inner.upgrade() {
                    let mut r = inner.write_reg();
                    if r.services
                        .get(&service_key)
                        .is_some_and(|e| e.handle == handle)
                    {
                        r.services.remove(&service_key);
                        debug!(service = %service_key, "service unregistered");
                    }
                }
            }),
        )?;
        reg.services.insert(
            service.clone(),
            ServiceEntry {
                handle,
                owner: owner.to_owned(),
                instance,
            },
        );
        debug!(plugin = owner, service = %service, "service registered");
        Ok(handle)
    }

    pub(crate) fn subscribe(
        self: &Arc<Self>,
        scope: ScopeId,
        topic: String,
        instance: Arc<dyn PluginInstance>,
    ) -> Result<Handle, KernelError> {
        let mut reg = self.write_reg();
        let handle = reg.scopes.alloc_handle();
        let topic_key = topic.clone();
        let weak_inner = Arc::downgrade(self);
        reg.scopes.track(
            scope,
            handle,
            Box::new(move || {
                if let Some(inner) = weak_inner.upgrade() {
                    let mut r = inner.write_reg();
                    if let Some(list) = r.subscriptions.get_mut(&topic_key) {
                        list.retain(|e| e.handle != handle);
                        if list.is_empty() {
                            r.subscriptions.remove(&topic_key);
                        }
                    }
                }
            }),
        )?;
        reg.subscriptions
            .entry(topic)
            .or_default()
            .push(SubscriptionEntry { handle, instance });
        Ok(handle)
    }

    pub(crate) fn intercept(
        self: &Arc<Self>,
        scope: ScopeId,
        topic: String,
        priority: i32,
        instance: Arc<dyn PluginInstance>,
    ) -> Result<Handle, KernelError> {
        let mut reg = self.write_reg();
        let handle = reg.scopes.alloc_handle();
        let topic_key = topic.clone();
        let weak_inner = Arc::downgrade(self);
        reg.scopes.track(
            scope,
            handle,
            Box::new(move || {
                if let Some(inner) = weak_inner.upgrade() {
                    let mut r = inner.write_reg();
                    if let Some(list) = r.interceptors.get_mut(&topic_key) {
                        list.retain(|e| e.handle != handle);
                        if list.is_empty() {
                            r.interceptors.remove(&topic_key);
                        }
                    }
                }
            }),
        )?;
        let list = reg.interceptors.entry(topic).or_default();
        list.push(InterceptorEntry {
            handle,
            priority,
            instance,
        });
        list.sort_by_key(|e| (e.priority, e.handle));
        Ok(handle)
    }

    pub(crate) fn dispose_handle(&self, handle: Handle) {
        let cleanup = self.write_reg().scopes.take_handle(handle);
        if let Some(f) = cleanup {
            f();
        }
    }

    pub(crate) fn dispose_scope(&self, scope: ScopeId) {
        let cleanups = self.write_reg().scopes.take_scope_cleanups(scope);
        for cleanup in cleanups {
            cleanup();
        }
    }

    pub(crate) async fn call_service_from(
        &self,
        caller: Option<&str>,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        let instance = self
            .read_reg()
            .services
            .get(service)
            .map(|e| Arc::clone(&e.instance))
            .ok_or_else(|| KernelError::ServiceNotFound(service.to_owned()))?;
        instance
            .invoke_service_from(caller, service, method, input)
            .await
    }

    pub(crate) async fn emit(
        &self,
        topic: &str,
        mut payload: Payload,
    ) -> Result<Payload, KernelError> {
        let interceptors: Vec<Arc<dyn PluginInstance>> = self
            .read_reg()
            .interceptors
            .get(topic)
            .map(|list| list.iter().map(|e| Arc::clone(&e.instance)).collect())
            .unwrap_or_default();

        for interceptor in interceptors {
            match interceptor.on_intercept(topic, payload).await? {
                InterceptOutcome::Pass(next) => payload = next,
                InterceptOutcome::Halt(final_payload) => return Ok(final_payload),
            }
        }

        let subscribers: Vec<Arc<dyn PluginInstance>> = self
            .read_reg()
            .subscriptions
            .get(topic)
            .map(|list| list.iter().map(|e| Arc::clone(&e.instance)).collect())
            .unwrap_or_default();

        for subscriber in subscribers {
            if let Err(err) = subscriber.on_event(topic, payload.clone()).await {
                warn!(topic, error = %err, "event subscriber returned error");
            }
        }

        Ok(payload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSnapshot {
    pub id: PluginId,
    pub version: String,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
    pub state: PluginState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelStatus {
    pub plugins: Vec<PluginSnapshot>,
    pub active_services: Vec<String>,
    pub active_subscriptions: usize,
    pub active_interceptors: usize,
    pub active_scopes: usize,
    pub active_handles: usize,
}

#[derive(Clone)]
pub struct Kernel {
    inner: Arc<KernelInner>,
}

impl Default for Kernel {
    fn default() -> Self {
        Self::new()
    }
}

impl Kernel {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(KernelInner {
                reg: RwLock::new(Registry::new()),
                loader: None,
            }),
        }
    }

    pub fn with_loader(loader: Arc<dyn PluginLoader>) -> Self {
        Self {
            inner: Arc::new(KernelInner {
                reg: RwLock::new(Registry::new()),
                loader: Some(loader),
            }),
        }
    }

    pub async fn load_bytes(
        &self,
        bytes: &[u8],
        config: Payload,
    ) -> Result<PluginId, KernelError> {
        let loader = self.inner.loader.as_ref().ok_or(KernelError::NoLoader)?;
        let instance = loader.load(bytes)?;
        self.register_plugin(instance, config).await
    }

    pub async fn register_plugin(
        &self,
        instance: Arc<dyn PluginInstance>,
        config: Payload,
    ) -> Result<PluginId, KernelError> {
        let manifest = instance.describe();
        let id = manifest.id.clone();

        {
            let mut reg = self.inner.write_reg();
            if reg.plugins.contains_key(&id) {
                return Err(KernelError::AlreadyRegistered(id));
            }
            let missing = reg.missing_requires(&manifest);
            reg.plugins.insert(
                id.clone(),
                PluginSlot {
                    manifest,
                    instance,
                    config,
                    state: PluginState::Pending { missing },
                    active_scope: None,
                },
            );
        }

        self.reconcile().await;
        Ok(id)
    }

    pub async fn unload(&self, plugin_id: &str) -> Result<(), KernelError> {
        let (instance, scope) = {
            let mut reg = self.inner.write_reg();
            let slot = reg
                .plugins
                .remove(plugin_id)
                .ok_or_else(|| KernelError::PluginNotFound(plugin_id.to_owned()))?;
            (slot.instance, slot.active_scope)
        };

        self.teardown_instance(plugin_id, &instance, scope).await;
        info!(plugin = plugin_id, "plugin unloaded");
        self.reconcile().await;
        Ok(())
    }

    pub async fn disable(&self, plugin_id: &str) -> Result<(), KernelError> {
        let (instance, scope) = {
            let mut reg = self.inner.write_reg();
            let slot = reg
                .plugins
                .get_mut(plugin_id)
                .ok_or_else(|| KernelError::PluginNotFound(plugin_id.to_owned()))?;
            slot.state = PluginState::Disabled;
            (Arc::clone(&slot.instance), slot.active_scope.take())
        };

        self.teardown_instance(plugin_id, &instance, scope).await;
        info!(plugin = plugin_id, "plugin disabled");
        self.reconcile().await;
        Ok(())
    }

    pub async fn enable(&self, plugin_id: &str) -> Result<(), KernelError> {
        let needs_reconcile = {
            let mut reg = self.inner.write_reg();
            let missing = {
                let slot = reg
                    .plugins
                    .get(plugin_id)
                    .ok_or_else(|| KernelError::PluginNotFound(plugin_id.to_owned()))?;
                if matches!(slot.state, PluginState::Active) {
                    return Ok(());
                }
                reg.missing_requires(&slot.manifest)
            };
            if let Some(slot) = reg.plugins.get_mut(plugin_id) {
                slot.state = PluginState::Pending { missing };
            }
            true
        };

        if needs_reconcile {
            info!(plugin = plugin_id, "plugin enabled");
            self.reconcile().await;
        }
        Ok(())
    }

    pub async fn reload_bytes(
        &self,
        plugin_id: &str,
        bytes: &[u8],
        new_config: Option<Payload>,
    ) -> Result<(), KernelError> {
        let loader = self.inner.loader.as_ref().ok_or(KernelError::NoLoader)?;
        let new_instance = loader.load(bytes)?;
        self.reload_plugin(plugin_id, new_instance, new_config).await
    }

    pub async fn reload_plugin(
        &self,
        plugin_id: &str,
        new_instance: Arc<dyn PluginInstance>,
        new_config: Option<Payload>,
    ) -> Result<(), KernelError> {
        let new_manifest = new_instance.describe();
        if new_manifest.id != plugin_id {
            return Err(KernelError::PluginIdMismatch {
                expected: plugin_id.to_owned(),
                actual: new_manifest.id,
            });
        }

        let (prev, old_scope) = self.snapshot_slot(plugin_id)?;
        let target_config = new_config.unwrap_or_else(|| prev.config.clone());

        self.teardown_instance(plugin_id, &prev.instance, old_scope)
            .await;

        let new_scope = self.install_slot(
            plugin_id,
            SlotSpec {
                manifest: new_manifest.clone(),
                instance: Arc::clone(&new_instance),
                config: target_config.clone(),
                should_activate: true,
            },
        )?;

        if let Some(scope_id) = new_scope {
            let ctx = self.make_context(scope_id, plugin_id, &new_instance);
            if let Err(mount_err) = new_instance.mount(ctx, target_config).await {
                warn!(plugin = plugin_id, error = %mount_err, "hot-swap mount failed; rolling back");
                self.inner.dispose_scope(scope_id);
                self.rollback_slot(plugin_id, prev).await?;
                self.reconcile().await;
                return Err(mount_err);
            }
        }

        info!(plugin = plugin_id, version = %new_manifest.version, "plugin hot-swapped");
        self.reconcile().await;
        Ok(())
    }

    pub async fn call_service(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        self.inner
            .call_service_from(None, service, method, input)
            .await
    }

    pub async fn emit(&self, topic: &str, data: Payload) -> Result<Payload, KernelError> {
        self.inner.emit(topic, data).await
    }

    pub fn status(&self) -> KernelStatus {
        let reg = self.inner.read_reg();
        let mut plugins: Vec<PluginSnapshot> = reg
            .plugins
            .values()
            .map(|slot| PluginSnapshot {
                id: slot.manifest.id.clone(),
                version: slot.manifest.version.clone(),
                provides: slot.manifest.provides.clone(),
                requires: slot.manifest.requires.clone(),
                state: slot.state.clone(),
            })
            .collect();
        plugins.sort_by(|a, b| a.id.cmp(&b.id));

        let mut active_services: Vec<String> = reg.services.keys().cloned().collect();
        active_services.sort();

        KernelStatus {
            plugins,
            active_services,
            active_subscriptions: reg.subscriptions.values().map(Vec::len).sum(),
            active_interceptors: reg.interceptors.values().map(Vec::len).sum(),
            active_scopes: reg.scopes.active_scope_count(),
            active_handles: reg.scopes.active_handle_count(),
        }
    }

    fn make_context(
        &self,
        scope: ScopeId,
        owner: &str,
        instance: &Arc<dyn PluginInstance>,
    ) -> Context {
        Context {
            inner: Arc::clone(&self.inner),
            scope,
            owner: owner.to_owned(),
            instance: Arc::clone(instance),
        }
    }

    fn snapshot_slot(
        &self,
        plugin_id: &str,
    ) -> Result<(PreviousPlugin, Option<ScopeId>), KernelError> {
        let reg = self.inner.read_reg();
        let slot = reg
            .plugins
            .get(plugin_id)
            .ok_or_else(|| KernelError::PluginNotFound(plugin_id.to_owned()))?;
        let prev = PreviousPlugin {
            manifest: slot.manifest.clone(),
            instance: Arc::clone(&slot.instance),
            config: slot.config.clone(),
            was_active: slot.active_scope.is_some(),
        };
        Ok((prev, slot.active_scope))
    }

    fn install_slot(
        &self,
        plugin_id: &str,
        spec: SlotSpec,
    ) -> Result<Option<ScopeId>, KernelError> {
        let mut reg = self.inner.write_reg();
        let missing = reg.missing_requires(&spec.manifest);
        let root = reg.scopes.root();
        let maybe_scope = if spec.should_activate && missing.is_empty() {
            Some(reg.scopes.fork(root)?)
        } else {
            None
        };
        let slot = reg
            .plugins
            .get_mut(plugin_id)
            .ok_or_else(|| KernelError::PluginNotFound(plugin_id.to_owned()))?;
        slot.manifest = spec.manifest;
        slot.instance = spec.instance;
        slot.config = spec.config;
        slot.active_scope = maybe_scope;
        slot.state = if maybe_scope.is_some() {
            PluginState::Active
        } else {
            PluginState::Pending { missing }
        };
        Ok(maybe_scope)
    }

    async fn rollback_slot(
        &self,
        plugin_id: &str,
        prev: PreviousPlugin,
    ) -> Result<(), KernelError> {
        let rb_scope = self.install_slot(
            plugin_id,
            SlotSpec {
                manifest: prev.manifest,
                instance: Arc::clone(&prev.instance),
                config: prev.config.clone(),
                should_activate: prev.was_active,
            },
        )?;
        if let Some(scope_id) = rb_scope {
            let ctx = self.make_context(scope_id, plugin_id, &prev.instance);
            if let Err(rb_err) = prev.instance.mount(ctx, prev.config).await {
                self.inner.dispose_scope(scope_id);
                let mut reg = self.inner.write_reg();
                if let Some(slot) = reg.plugins.get_mut(plugin_id) {
                    slot.active_scope = None;
                    slot.state = PluginState::Failed(rb_err.to_string());
                }
            }
        }
        Ok(())
    }

    async fn teardown_instance(
        &self,
        plugin_id: &str,
        instance: &Arc<dyn PluginInstance>,
        scope: Option<ScopeId>,
    ) {
        if let Some(scope_id) = scope {
            if let Err(err) = instance.unmount().await {
                warn!(plugin = plugin_id, error = %err, "plugin unmount error");
            }
            self.inner.dispose_scope(scope_id);
            if let Ok(payload) = Payload::json(&serde_json::json!({ "plugin_id": plugin_id })) {
                let _ = self.inner.emit("kernel.plugin.deactivated", payload).await;
            }
        }
    }

    async fn reconcile(&self) {
        loop {
            if self.suspend_deprived_plugins().await {
                continue;
            }
            if !self.activate_ready_plugins().await {
                break;
            }
        }
    }

    async fn suspend_deprived_plugins(&self) -> bool {
        let to_suspend = {
            let mut reg = self.inner.write_reg();
            let ids: Vec<PluginId> = reg.plugins.keys().cloned().collect();
            let mut list = Vec::new();
            for id in ids {
                let missing = match reg.plugins.get(&id) {
                    Some(slot) if slot.active_scope.is_some() => {
                        reg.missing_requires(&slot.manifest)
                    }
                    _ => continue,
                };
                if !missing.is_empty()
                    && let Some(slot) = reg.plugins.get_mut(&id)
                    && let Some(scope_id) = slot.active_scope.take()
                {
                    slot.state = PluginState::Pending {
                        missing: missing.clone(),
                    };
                    list.push((id, Arc::clone(&slot.instance), scope_id, missing));
                }
            }
            list
        };

        if to_suspend.is_empty() {
            return false;
        }
        for (id, instance, scope_id, missing) in to_suspend {
            debug!(plugin = %id, ?missing, "suspending plugin");
            self.teardown_instance(&id, &instance, Some(scope_id)).await;
        }
        true
    }

    async fn activate_ready_plugins(&self) -> bool {
        let to_activate = self.take_ready_plugins();
        if to_activate.is_empty() {
            return false;
        }
        for (id, instance, config, scope_id) in to_activate {
            let ctx = self.make_context(scope_id, &id, &instance);
            match instance.mount(ctx, config).await {
                Ok(()) => info!(plugin = %id, "plugin mounted"),
                Err(err) => {
                    warn!(plugin = %id, error = %err, "plugin mount failed");
                    self.inner.dispose_scope(scope_id);
                    let mut reg = self.inner.write_reg();
                    if let Some(slot) = reg.plugins.get_mut(&id) {
                        slot.active_scope = None;
                        slot.state = PluginState::Failed(err.to_string());
                    }
                }
            }
        }
        true
    }

    fn take_ready_plugins(&self) -> Vec<(PluginId, Arc<dyn PluginInstance>, Payload, ScopeId)> {
        let mut reg = self.inner.write_reg();
        let root = reg.scopes.root();
        let mut ids: Vec<PluginId> = reg.plugins.keys().cloned().collect();
        ids.sort();

        let mut list = Vec::new();
        for id in ids {
            let missing = match reg.plugins.get(&id) {
                Some(slot) if matches!(slot.state, PluginState::Pending { .. }) => {
                    reg.missing_requires(&slot.manifest)
                }
                _ => continue,
            };
            if !missing.is_empty() {
                if let Some(slot) = reg.plugins.get_mut(&id) {
                    slot.state = PluginState::Pending { missing };
                }
                continue;
            }
            if let Ok(scope_id) = reg.scopes.fork(root)
                && let Some(slot) = reg.plugins.get_mut(&id)
            {
                slot.active_scope = Some(scope_id);
                slot.state = PluginState::Active;
                list.push((id, Arc::clone(&slot.instance), slot.config.clone(), scope_id));
            }
        }
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct ProviderPlugin {
        version: String,
        prefix: String,
        fail_mount: bool,
        dispose_log: Arc<Mutex<Vec<String>>>,
    }

    impl PluginInstance for ProviderPlugin {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.provider".into(),
                version: self.version.clone(),
                provides: vec!["service.greet".into()],
                requires: vec![],
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> crate::BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let log = Arc::clone(&self.dispose_log);
                let v = self.version.clone();
                ctx.on_dispose(Box::new(move || {
                    log.lock().unwrap().push(format!("{v}:first"));
                }))?;

                ctx.provide_service("service.greet")?;
                ctx.subscribe("events.ping")?;

                let child = ctx.fork()?;
                let log_child = Arc::clone(&self.dispose_log);
                let v_child = self.version.clone();
                child.on_dispose(Box::new(move || {
                    log_child.lock().unwrap().push(format!("{v_child}:child"));
                }))?;

                let log2 = Arc::clone(&self.dispose_log);
                let v2 = self.version.clone();
                ctx.on_dispose(Box::new(move || {
                    log2.lock().unwrap().push(format!("{v2}:second"));
                }))?;

                if self.fail_mount {
                    return Err(KernelError::plugin("boom", "simulated mount failure"));
                }
                Ok(())
            })
        }

        fn invoke_service<'a>(
            &'a self,
            _service: &'a str,
            _method: &'a str,
            input: Payload,
        ) -> crate::BoxFuture<'a, Result<Payload, KernelError>> {
            Box::pin(async move {
                let name: String = input.parse_json()?;
                Payload::json(&format!("{}: {name}", self.prefix))
            })
        }
    }

    struct ConsumerPlugin {
        ctx_cell: Mutex<Option<Context>>,
    }

    impl ConsumerPlugin {
        fn new() -> Self {
            Self {
                ctx_cell: Mutex::new(None),
            }
        }
    }

    impl PluginInstance for ConsumerPlugin {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.consumer".into(),
                version: "0.1.0".into(),
                provides: vec!["service.shout".into()],
                requires: vec!["service.greet".into()],
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> crate::BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                ctx.provide_service("service.shout")?;
                *self.ctx_cell.lock().unwrap() = Some(ctx);
                Ok(())
            })
        }

        fn invoke_service<'a>(
            &'a self,
            _service: &'a str,
            _method: &'a str,
            input: Payload,
        ) -> crate::BoxFuture<'a, Result<Payload, KernelError>> {
            Box::pin(async move {
                let ctx = self.ctx_cell.lock().unwrap().clone().unwrap();
                let res = ctx.call_service("service.greet", "greet", input).await?;
                let text: String = res.parse_json()?;
                Payload::json(&text.to_uppercase())
            })
        }
    }

    struct InterceptorPlugin {
        id: String,
        priority: i32,
        suffix: String,
        halt: bool,
    }

    impl PluginInstance for InterceptorPlugin {
        fn describe(&self) -> Manifest {
            Manifest {
                id: self.id.clone(),
                version: "0.1.0".into(),
                provides: vec![],
                requires: vec![],
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> crate::BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                ctx.intercept("msg.pipe", self.priority)?;
                Ok(())
            })
        }

        fn on_intercept<'a>(
            &'a self,
            _topic: &'a str,
            data: Payload,
        ) -> crate::BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
            Box::pin(async move {
                let mut s: String = data.parse_json()?;
                s.push_str(&self.suffix);
                let out = Payload::json(&s)?;
                if self.halt {
                    Ok(InterceptOutcome::Halt(out))
                } else {
                    Ok(InterceptOutcome::Pass(out))
                }
            })
        }
    }

    async fn call_shout(kernel: &Kernel, name: &str) -> String {
        kernel
            .call_service("service.shout", "go", Payload::json(&name).unwrap())
            .await
            .unwrap()
            .parse_json()
            .unwrap()
    }

    #[tokio::test]
    async fn reactive_di_and_lifo_disposal() {
        let kernel = Kernel::new();
        let dispose_log = Arc::new(Mutex::new(Vec::new()));

        kernel
            .register_plugin(Arc::new(ConsumerPlugin::new()), Payload::empty())
            .await
            .unwrap();
        let st = kernel.status();
        assert_eq!(
            st.plugins[0].state,
            PluginState::Pending {
                missing: vec!["service.greet".into()]
            }
        );

        kernel
            .register_plugin(
                Arc::new(ProviderPlugin {
                    version: "1.0.0".into(),
                    prefix: "hello".into(),
                    fail_mount: false,
                    dispose_log: Arc::clone(&dispose_log),
                }),
                Payload::empty(),
            )
            .await
            .unwrap();
        assert_eq!(call_shout(&kernel, "Nacho").await, "HELLO: NACHO");

        kernel.unload("test.provider").await.unwrap();
        assert_eq!(
            *dispose_log.lock().unwrap(),
            vec!["1.0.0:child", "1.0.0:second", "1.0.0:first"]
        );
        let st_after = kernel.status();
        assert_eq!(st_after.active_services.len(), 0);
        assert_eq!(st_after.active_subscriptions, 0);
        assert_eq!(st_after.active_scopes, 0);
        assert_eq!(st_after.active_handles, 0);
        assert_eq!(
            st_after.plugins[0].state,
            PluginState::Pending {
                missing: vec!["service.greet".into()]
            }
        );
    }

    #[tokio::test]
    async fn hot_swap_and_rollback() {
        let kernel = Kernel::new();
        let dispose_log = Arc::new(Mutex::new(Vec::new()));

        kernel
            .register_plugin(Arc::new(ConsumerPlugin::new()), Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(
                Arc::new(ProviderPlugin {
                    version: "1.0.0".into(),
                    prefix: "hello".into(),
                    fail_mount: false,
                    dispose_log: Arc::clone(&dispose_log),
                }),
                Payload::empty(),
            )
            .await
            .unwrap();

        kernel
            .reload_plugin(
                "test.provider",
                Arc::new(ProviderPlugin {
                    version: "2.0.0".into(),
                    prefix: "meow".into(),
                    fail_mount: false,
                    dispose_log: Arc::clone(&dispose_log),
                }),
                None,
            )
            .await
            .unwrap();
        assert_eq!(call_shout(&kernel, "Nacho").await, "MEOW: NACHO");

        let err = kernel
            .reload_plugin(
                "test.provider",
                Arc::new(ProviderPlugin {
                    version: "3.0.0".into(),
                    prefix: "broken".into(),
                    fail_mount: true,
                    dispose_log: Arc::clone(&dispose_log),
                }),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::Plugin { .. }));
        assert_eq!(call_shout(&kernel, "Nacho").await, "MEOW: NACHO");
    }

    #[tokio::test]
    async fn waterfall_interceptors_order_and_halt() {
        let kernel = Kernel::new();
        kernel
            .register_plugin(
                Arc::new(InterceptorPlugin {
                    id: "int.b".into(),
                    priority: 20,
                    suffix: "->B".into(),
                    halt: false,
                }),
                Payload::empty(),
            )
            .await
            .unwrap();
        kernel
            .register_plugin(
                Arc::new(InterceptorPlugin {
                    id: "int.a".into(),
                    priority: 10,
                    suffix: "->A".into(),
                    halt: false,
                }),
                Payload::empty(),
            )
            .await
            .unwrap();

        let res: String = kernel
            .emit("msg.pipe", Payload::json(&"start").unwrap())
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(res, "start->A->B");

        kernel
            .register_plugin(
                Arc::new(InterceptorPlugin {
                    id: "int.stop".into(),
                    priority: 15,
                    suffix: "->HALT".into(),
                    halt: true,
                }),
                Payload::empty(),
            )
            .await
            .unwrap();

        let halted: String = kernel
            .emit("msg.pipe", Payload::json(&"start").unwrap())
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(halted, "start->A->HALT");

        kernel.unload("int.stop").await.unwrap();
        let restored: String = kernel
            .emit("msg.pipe", Payload::json(&"start").unwrap())
            .await
            .unwrap()
            .parse_json()
            .unwrap();
        assert_eq!(restored, "start->A->B");
    }

    #[tokio::test]
    async fn disable_and_enable_cascade_dependents_without_leaks() {
        let kernel = Kernel::new();
        let log = Arc::new(Mutex::new(Vec::new()));
        kernel
            .register_plugin(
                Arc::new(ProviderPlugin {
                    version: "1.0.0".into(),
                    prefix: "hi".into(),
                    fail_mount: false,
                    dispose_log: Arc::clone(&log),
                }),
                Payload::empty(),
            )
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(ConsumerPlugin::new()), Payload::empty())
            .await
            .unwrap();

        kernel.disable("test.provider").await.unwrap();
        let disabled = kernel.status();
        assert_eq!(disabled.active_services.len(), 0);
        assert_eq!(disabled.active_scopes, 0);
        assert_eq!(disabled.active_handles, 0);
        assert!(
            disabled
                .plugins
                .iter()
                .any(|p| p.id == "test.provider" && p.state == PluginState::Disabled)
        );
        assert!(disabled.plugins.iter().any(|p| {
            p.id == "test.consumer"
                && matches!(&p.state, PluginState::Pending { missing } if missing == &["service.greet"])
        }));

        kernel.enable("test.provider").await.unwrap();
        let restored = kernel.status();
        assert_eq!(
            restored.active_services,
            vec!["service.greet".to_owned(), "service.shout".to_owned()]
        );
        assert!(
            restored
                .plugins
                .iter()
                .all(|p| p.state == PluginState::Active)
        );
    }
}

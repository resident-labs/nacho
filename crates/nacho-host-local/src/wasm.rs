use std::collections::VecDeque;
use std::sync::{Arc, MutexGuard, PoisonError};

use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
    PluginLoader,
};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../nacho-wit/wit",
        world: "plugin",
        imports: { default: async },
        exports: { default: async },
    });
}

use bindings::nacho::kernel::host::Host;
use bindings::nacho::kernel::types as wit;

struct HostState {
    wasi: WasiCtx,
    table: ResourceTable,
    ctx: Option<Context>,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl bindings::nacho::kernel::types::Host for HostState {}

impl Host for HostState {
    async fn provide_service(&mut self, service: String) -> Result<u64, wit::PluginError> {
        let ctx = self.ctx.as_ref().ok_or_else(|| wit::PluginError {
            code: "no_context".into(),
            message: "plugin context is not active".into(),
        })?;
        ctx.provide_service(service)
            .map(|h| h.0)
            .map_err(kernel_err_to_wit)
    }

    async fn call_service(
        &mut self,
        service: String,
        method: String,
        input: wit::Payload,
    ) -> Result<wit::Payload, wit::PluginError> {
        let ctx = self.ctx.clone().ok_or_else(|| wit::PluginError {
            code: "no_context".into(),
            message: "plugin context is not active".into(),
        })?;
        ctx.call_service(&service, &method, wit_to_payload(input))
            .await
            .map(payload_to_wit)
            .map_err(kernel_err_to_wit)
    }

    async fn subscribe(&mut self, topic: String) -> Result<u64, wit::PluginError> {
        let ctx = self.ctx.as_ref().ok_or_else(|| wit::PluginError {
            code: "no_context".into(),
            message: "plugin context is not active".into(),
        })?;
        ctx.subscribe(topic)
            .map(|h| h.0)
            .map_err(kernel_err_to_wit)
    }

    async fn intercept(&mut self, topic: String, priority: i32) -> Result<u64, wit::PluginError> {
        let ctx = self.ctx.as_ref().ok_or_else(|| wit::PluginError {
            code: "no_context".into(),
            message: "plugin context is not active".into(),
        })?;
        ctx.intercept(topic, priority)
            .map(|h| h.0)
            .map_err(kernel_err_to_wit)
    }

    async fn emit(
        &mut self,
        topic: String,
        data: wit::Payload,
    ) -> Result<wit::Payload, wit::PluginError> {
        let ctx = self.ctx.clone().ok_or_else(|| wit::PluginError {
            code: "no_context".into(),
            message: "plugin context is not active".into(),
        })?;
        ctx.emit(&topic, wit_to_payload(data))
            .await
            .map(payload_to_wit)
            .map_err(kernel_err_to_wit)
    }

    async fn dispose(&mut self, h: u64) {
        if let Some(ctx) = self.ctx.as_ref() {
            ctx.dispose(nacho_kernel::Handle(h));
        }
    }

    async fn log(&mut self, level: String, message: String) {
        let plugin = self
            .ctx
            .as_ref()
            .map(|c| c.owner().to_owned())
            .unwrap_or_else(|| "wasm".into());
        match level.as_str() {
            "error" => error!(%plugin, "{message}"),
            "warn" => warn!(%plugin, "{message}"),
            "debug" => debug!(%plugin, "{message}"),
            _ => info!(%plugin, "{message}"),
        }
    }
}

struct WasmRuntime {
    store: Store<HostState>,
    instance: bindings::Plugin,
}

impl WasmRuntime {
    async fn deliver_event(&mut self, topic: &str, data: Payload) -> Result<(), KernelError> {
        let res = self
            .instance
            .nacho_kernel_lifecycle()
            .call_on_event(&mut self.store, topic, &payload_to_wit(data))
            .await
            .map_err(trap_to_kernel_err)?;
        res.map_err(wit_to_kernel_err)
    }
}

tokio::task_local! {
    static HELD_BY_TASK: Vec<usize>;
}

pub struct WasmPluginInstance {
    manifest: Manifest,
    runtime: Mutex<WasmRuntime>,
    reentrant_events: std::sync::Mutex<VecDeque<(String, Payload)>>,
}

impl WasmPluginInstance {
    fn key(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn held_by_current_task(&self) -> bool {
        HELD_BY_TASK
            .try_with(|held| held.contains(&self.key()))
            .unwrap_or(false)
    }

    fn hold<F: Future>(&self, call: F) -> impl Future<Output = F::Output> {
        let mut held = HELD_BY_TASK.try_with(Clone::clone).unwrap_or_default();
        held.push(self.key());
        HELD_BY_TASK.scope(held, call)
    }

    fn reentrant_events(&self) -> MutexGuard<'_, VecDeque<(String, Payload)>> {
        self.reentrant_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn deliver_reentrant_events(&self, rt: &mut WasmRuntime) {
        loop {
            let Some((topic, data)) = self.reentrant_events().pop_front() else {
                return;
            };
            if let Err(err) = self.hold(rt.deliver_event(&topic, data)).await {
                let plugin = &self.manifest.id;
                warn!(%plugin, %topic, error = %err, "event subscriber returned error");
            }
        }
    }
}

impl PluginInstance for WasmPluginInstance {
    fn describe(&self) -> Manifest {
        self.manifest.clone()
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let mut rt = self.runtime.lock().await;
            rt.store.data_mut().ctx = Some(ctx);
            let res = self
                .hold(async {
                    let WasmRuntime { store, instance } = &mut *rt;
                    instance
                        .nacho_kernel_lifecycle()
                        .call_mount(&mut *store, &payload_to_wit(config))
                        .await
                })
                .await;
            let res = res.map_err(trap_to_kernel_err);
            if !matches!(res, Ok(Ok(()))) {
                self.reentrant_events().clear();
            }
            self.deliver_reentrant_events(&mut rt).await;
            if let Err(err) = res? {
                rt.store.data_mut().ctx = None;
                return Err(wit_to_kernel_err(err));
            }
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let mut rt = self.runtime.lock().await;
            let res = self
                .hold(async {
                    let WasmRuntime { store, instance } = &mut *rt;
                    instance
                        .nacho_kernel_lifecycle()
                        .call_unmount(&mut *store)
                        .await
                })
                .await;
            self.deliver_reentrant_events(&mut rt).await;
            let res = res.map_err(trap_to_kernel_err)?;
            rt.store.data_mut().ctx = None;
            res.map_err(wit_to_kernel_err)
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let mut rt = self.runtime.lock().await;
            let res = self
                .hold(async {
                    let WasmRuntime { store, instance } = &mut *rt;
                    instance
                        .nacho_kernel_lifecycle()
                        .call_invoke_service(&mut *store, service, method, &payload_to_wit(input))
                        .await
                })
                .await;
            self.deliver_reentrant_events(&mut rt).await;
            res.map_err(trap_to_kernel_err)?
                .map(wit_to_payload)
                .map_err(wit_to_kernel_err)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if self.held_by_current_task() {
                self.reentrant_events().push_back((topic.to_owned(), data));
                return Ok(());
            }
            let mut rt = self.runtime.lock().await;
            let res = self.hold(rt.deliver_event(topic, data)).await;
            self.deliver_reentrant_events(&mut rt).await;
            res
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            let mut rt = self.runtime.lock().await;
            let res = self
                .hold(async {
                    let WasmRuntime { store, instance } = &mut *rt;
                    instance
                        .nacho_kernel_lifecycle()
                        .call_on_intercept(&mut *store, topic, &payload_to_wit(data))
                        .await
                })
                .await;
            self.deliver_reentrant_events(&mut rt).await;
            res.map_err(trap_to_kernel_err)?
                .map(|outcome| match outcome {
                    wit::InterceptOutcome::Pass(p) => InterceptOutcome::Pass(wit_to_payload(p)),
                    wit::InterceptOutcome::Halt(p) => InterceptOutcome::Halt(wit_to_payload(p)),
                })
                .map_err(wit_to_kernel_err)
        })
    }
}

pub struct WasmtimeLoader {
    engine: Engine,
    linker: Arc<Linker<HostState>>,
    handle: tokio::runtime::Handle,
}

impl WasmtimeLoader {
    pub fn new(handle: tokio::runtime::Handle) -> Result<Self, KernelError> {
        let mut config = Config::new();
        config.wasm_component_model(true);

        let engine = Engine::new(&config).map_err(|e| KernelError::Loader(e.to_string()))?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .map_err(|e| KernelError::Loader(e.to_string()))?;
        bindings::Plugin::add_to_linker::<_, wasmtime::component::HasSelf<_>>(&mut linker, |s| s)
            .map_err(|e| KernelError::Loader(e.to_string()))?;

        Ok(Self {
            engine,
            linker: Arc::new(linker),
            handle,
        })
    }

    pub async fn load_async(&self, bytes: &[u8]) -> Result<Arc<WasmPluginInstance>, KernelError> {
        let component = Component::from_binary(&self.engine, bytes)
            .map_err(|e| KernelError::Loader(format!("invalid wasm component: {e}")))?;

        let wasi = WasiCtxBuilder::new().inherit_stdio().build();
        let mut store = Store::new(
            &self.engine,
            HostState {
                wasi,
                table: ResourceTable::new(),
                ctx: None,
            },
        );

        let instance = bindings::Plugin::instantiate_async(&mut store, &component, &self.linker)
            .await
            .map_err(|e| KernelError::Loader(format!("wasm instantiation failed: {e}")))?;

        let wit_manifest = instance
            .nacho_kernel_lifecycle()
            .call_describe(&mut store)
            .await
            .map_err(trap_to_kernel_err)?;

        let manifest = Manifest {
            id: wit_manifest.id,
            version: wit_manifest.version,
            provides: wit_manifest.provides,
            requires: wit_manifest.requires,
        };

        Ok(Arc::new(WasmPluginInstance {
            manifest,
            runtime: Mutex::new(WasmRuntime { store, instance }),
            reentrant_events: std::sync::Mutex::default(),
        }))
    }
}

impl PluginLoader for WasmtimeLoader {
    fn load(&self, bytes: &[u8]) -> Result<Arc<dyn PluginInstance>, KernelError> {
        let bytes = bytes.to_vec();
        let engine = self.engine.clone();
        let linker = Arc::clone(&self.linker);
        let handle = self.handle.clone();

        let instance = tokio::task::block_in_place(|| {
            handle.block_on(async move {
                let component = Component::from_binary(&engine, &bytes)
                    .map_err(|e| KernelError::Loader(format!("invalid wasm component: {e}")))?;
                let wasi = WasiCtxBuilder::new().inherit_stdio().build();
                let mut store = Store::new(
                    &engine,
                    HostState {
                        wasi,
                        table: ResourceTable::new(),
                        ctx: None,
                    },
                );
                let instance =
                    bindings::Plugin::instantiate_async(&mut store, &component, &linker)
                        .await
                        .map_err(|e| {
                            KernelError::Loader(format!("wasm instantiation failed: {e}"))
                        })?;
                let wit_manifest = instance
                    .nacho_kernel_lifecycle()
                    .call_describe(&mut store)
                    .await
                    .map_err(trap_to_kernel_err)?;

                let manifest = Manifest {
                    id: wit_manifest.id,
                    version: wit_manifest.version,
                    provides: wit_manifest.provides,
                    requires: wit_manifest.requires,
                };

                Ok::<Arc<dyn PluginInstance>, KernelError>(Arc::new(WasmPluginInstance {
                    manifest,
                    runtime: Mutex::new(WasmRuntime { store, instance }),
                    reentrant_events: std::sync::Mutex::default(),
                }))
            })
        })?;

        Ok(instance)
    }
}

fn payload_to_wit(p: Payload) -> wit::Payload {
    wit::Payload {
        content_type: p.content_type,
        body: p.body,
    }
}

fn wit_to_payload(p: wit::Payload) -> Payload {
    Payload {
        content_type: p.content_type,
        body: p.body,
    }
}

fn kernel_err_to_wit(e: KernelError) -> wit::PluginError {
    match e {
        KernelError::Plugin { code, message } => wit::PluginError { code, message },
        other => wit::PluginError {
            code: "kernel".into(),
            message: other.to_string(),
        },
    }
}

fn wit_to_kernel_err(e: wit::PluginError) -> KernelError {
    KernelError::Plugin {
        code: e.code,
        message: e.message,
    }
}

fn trap_to_kernel_err(e: impl std::fmt::Display) -> KernelError {
    KernelError::Plugin {
        code: "wasm_trap".into(),
        message: e.to_string(),
    }
}

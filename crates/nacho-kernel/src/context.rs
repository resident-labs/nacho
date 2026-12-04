use std::sync::Arc;

use crate::kernel::KernelInner;
use crate::plugin::PluginInstance;
use crate::scope::{DisposeFn, ScopeId};
use crate::types::{Handle, KernelError, Payload, PluginId};

#[derive(Clone)]
pub struct Context {
    pub(crate) inner: Arc<KernelInner>,
    pub(crate) scope: ScopeId,
    pub(crate) owner: PluginId,
    pub(crate) instance: Arc<dyn PluginInstance>,
}

impl Context {
    pub fn scope(&self) -> ScopeId {
        self.scope
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn fork(&self) -> Result<Context, KernelError> {
        let child_scope = self.inner.fork_scope(self.scope)?;
        Ok(Context {
            inner: Arc::clone(&self.inner),
            scope: child_scope,
            owner: self.owner.clone(),
            instance: Arc::clone(&self.instance),
        })
    }

    pub fn provide_service(&self, service: impl Into<String>) -> Result<Handle, KernelError> {
        self.inner.provide_service(
            self.scope,
            &self.owner,
            service.into(),
            Arc::clone(&self.instance),
        )
    }

    pub async fn call_service(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        self.inner
            .call_service_from(Some(&self.owner), service, method, input)
            .await
    }

    pub fn subscribe(&self, topic: impl Into<String>) -> Result<Handle, KernelError> {
        self.inner
            .subscribe(self.scope, topic.into(), Arc::clone(&self.instance))
    }

    pub fn intercept(
        &self,
        topic: impl Into<String>,
        priority: i32,
    ) -> Result<Handle, KernelError> {
        self.inner.intercept(
            self.scope,
            topic.into(),
            priority,
            Arc::clone(&self.instance),
        )
    }

    pub async fn emit(&self, topic: &str, data: Payload) -> Result<Payload, KernelError> {
        self.inner.emit(topic, data).await
    }

    pub fn on_dispose(&self, cleanup: DisposeFn) -> Result<Handle, KernelError> {
        self.inner.track_custom_disposable(self.scope, cleanup)
    }

    pub fn dispose(&self, handle: Handle) {
        self.inner.dispose_handle(handle);
    }

    pub fn dispose_self(&self) {
        self.inner.dispose_scope(self.scope);
    }
}

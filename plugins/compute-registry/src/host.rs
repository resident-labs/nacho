use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

#[derive(Debug, Clone)]
pub(crate) struct HostError {
    pub code: String,
    pub message: String,
}

impl HostError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) type HostFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub(crate) struct PlacementGuard {
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
impl PlacementGuard {
    pub(crate) fn none() -> Self {
        Self { _guard: None }
    }

    pub(crate) fn held(guard: tokio::sync::OwnedMutexGuard<()>) -> Self {
        Self {
            _guard: Some(guard),
        }
    }
}

#[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
pub(crate) struct PlacementGuard;

#[cfg(not(all(feature = "native", not(target_arch = "wasm32"))))]
impl PlacementGuard {
    pub(crate) fn none() -> Self {
        Self
    }
}

pub(crate) trait Host: Sync {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>>;

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>>;

    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64)
    }

    fn acquire_placement_lock<'a>(&'a self) -> HostFuture<'a, PlacementGuard> {
        Box::pin(async { PlacementGuard::none() })
    }
}

pub(crate) async fn call_json<H, Req, Res>(
    host: &H,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<Res, HostError>
where
    H: Host,
    Req: Serialize,
    Res: DeserializeOwned,
{
    let input = serde_json::to_value(request)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let output = host.call(service, method, input).await?;
    serde_json::from_value(output).map_err(|error| HostError::new("deserialize", error.to_string()))
}

pub(crate) async fn call_void<H, Req>(
    host: &H,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<(), HostError>
where
    H: Host,
    Req: Serialize,
{
    let input = serde_json::to_value(request)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let _ = host.call(service, method, input).await?;
    Ok(())
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|error| HostError::new("serialize", error.to_string()))
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("deserialize", error.to_string()))
}

#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

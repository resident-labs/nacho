use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, GetEventsRes};
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq, LogAppendReq,
    LogAppendRes, LogEntry, LogReadReq, LogReadRes,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::api;
use crate::codec;
use crate::fault::Fault;
use crate::store::Store;

pub struct NativeStore<'a> {
    ctx: &'a Context,
}

impl<'a> NativeStore<'a> {
    pub fn new(ctx: &'a Context) -> Self {
        Self { ctx }
    }

    async fn call<Req: Serialize, Res: DeserializeOwned>(
        &self,
        method: &str,
        request: &Req,
    ) -> Result<Res, Fault> {
        let input = Payload::json(request)?;
        let output = self.ctx.call_service(services::STORAGE, method, input).await?;
        Ok(output.parse_json()?)
    }

    async fn send<Req: Serialize>(&self, method: &str, request: &Req) -> Result<(), Fault> {
        let input = Payload::json(request)?;
        self.ctx.call_service(services::STORAGE, method, input).await?;
        Ok(())
    }
}

impl Store for NativeStore<'_> {
    async fn kv_get(&self, namespace: &str, key: &str) -> Result<Option<Value>, Fault> {
        let request = KvGetReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        };
        let response: KvGetRes = self.call("kv_get", &request).await?;
        Ok(response.value)
    }

    async fn kv_put(&self, namespace: &str, key: &str, value: Value) -> Result<(), Fault> {
        let request = KvPutReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value,
        };
        self.send("kv_put", &request).await
    }

    async fn kv_delete(&self, namespace: &str, key: &str) -> Result<(), Fault> {
        let request = KvDeleteReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        };
        self.send("kv_delete", &request).await
    }

    async fn kv_list(&self, namespace: &str, prefix: &str) -> Result<Vec<KvEntry>, Fault> {
        let request = KvListReq {
            namespace: namespace.to_owned(),
            prefix: prefix.to_owned(),
        };
        let response: KvListRes = self.call("kv_list", &request).await?;
        Ok(response.entries)
    }

    async fn log_append(&self, stream: &str, data: Value) -> Result<u64, Fault> {
        let request = LogAppendReq {
            stream: stream.to_owned(),
            data,
            expected_seq: None,
        };
        let response: LogAppendRes = self.call("log_append", &request).await?;
        Ok(response.seq)
    }

    async fn log_read(
        &self,
        stream: &str,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<Vec<LogEntry>, Fault> {
        let request = LogReadReq {
            stream: stream.to_owned(),
            after_seq,
            limit,
        };
        let response: LogReadRes = self.call("log_read", &request).await?;
        Ok(response.entries)
    }

    async fn emit(&self, topic: &str, data: Value) -> Result<(), Fault> {
        self.ctx.emit(topic, Payload::json(&data)?).await?;
        Ok(())
    }
}

pub struct SessionLogNativePlugin {
    context: Mutex<Option<Context>>,
    events_cache: RwLock<HashMap<String, Arc<[u8]>>>,
}

impl SessionLogNativePlugin {
    pub fn new() -> Self {
        Self {
            context: Mutex::new(None),
            events_cache: RwLock::new(HashMap::new()),
        }
    }

    fn recovered(&self) -> MutexGuard<'_, Option<Context>> {
        self.context
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mounted(&self) -> Result<Context, KernelError> {
        self.recovered().clone().ok_or_else(|| {
            KernelError::plugin("not_mounted", "session-log native plugin is not mounted")
        })
    }

    async fn cached_get_events(
        &self,
        store: &NativeStore<'_>,
        body: &[u8],
    ) -> Result<Payload, KernelError> {
        let req: GetEventsReq = codec::decode(body)?;
        let cacheable = req.after_seq == 0 && req.limit.is_none();
        if cacheable {
            let guard = self.events_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(bytes) = guard.get(&req.session_id) {
                return Ok(json_payload(bytes));
            }
        }
        let entries = store
            .log_read(&codec::stream(&req.session_id), req.after_seq, req.limit)
            .await?;
        let events = entries
            .iter()
            .map(|entry| codec::event_from_record(entry.seq, &req.session_id, &entry.data))
            .collect();
        let payload = Payload::json(&GetEventsRes { events })?;
        if cacheable {
            let mut guard = self.events_cache.write().unwrap_or_else(|e| e.into_inner());
            guard.insert(req.session_id, Arc::from(payload.body.as_slice()));
        }
        Ok(payload)
    }

    fn invalidate_from_input(&self, method: &str, body: &[u8]) {
        if !matches!(method, "append_event" | "delete_session" | "fork_session") {
            return;
        }
        let mut guard = self.events_cache.write().unwrap_or_else(|e| e.into_inner());
        let parsed = serde_json::from_slice::<Value>(body).ok();
        let target = parsed.as_ref().and_then(|v| {
            v.get("session_id")
                .or_else(|| v.get("id"))
                .or_else(|| v.get("new_session_id"))
                .and_then(Value::as_str)
        });
        if let Some(id) = target {
            guard.remove(id);
        } else {
            guard.clear();
        }
    }
}

fn json_payload(bytes: &[u8]) -> Payload {
    Payload {
        content_type: "application/json".to_owned(),
        body: bytes.to_vec(),
    }
}

impl Default for SessionLogNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for SessionLogNativePlugin {
    fn describe(&self) -> Manifest {
        crate::kernel_manifest()
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::SESSION)?;
            *self.recovered() = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.recovered().take();
            self.events_cache
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != services::SESSION {
                return Err(KernelError::plugin(
                    "unknown_service",
                    format!("unsupported service {service}"),
                ));
            }
            let context = self.mounted()?;
            let store = NativeStore::new(&context);
            if method == "get_events" {
                return self.cached_get_events(&store, &input.body).await;
            }
            let output = api::handle(&store, method, &input.body).await?;
            self.invalidate_from_input(method, &input.body);
            Payload::json(&output)
        })
    }
}
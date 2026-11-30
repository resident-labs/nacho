use std::future::Future;

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq, LogAppendReq,
    LogAppendRes, LogEntry, LogReadReq, LogReadRes,
};
use nacho_sdk::{Payload, PluginCtx};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::fault::Fault;

#[cfg(target_arch = "wasm32")]
pub trait MaybeSend {}

#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSend for T {}

#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSend: Send {}

#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + ?Sized> MaybeSend for T {}

pub trait Store {
    fn kv_get(
        &self,
        namespace: &str,
        key: &str,
    ) -> impl Future<Output = Result<Option<Value>, Fault>> + MaybeSend;

    fn kv_put(
        &self,
        namespace: &str,
        key: &str,
        value: Value,
    ) -> impl Future<Output = Result<(), Fault>> + MaybeSend;

    fn kv_delete(
        &self,
        namespace: &str,
        key: &str,
    ) -> impl Future<Output = Result<(), Fault>> + MaybeSend;

    fn kv_list(
        &self,
        namespace: &str,
        prefix: &str,
    ) -> impl Future<Output = Result<Vec<KvEntry>, Fault>> + MaybeSend;

    fn log_append(
        &self,
        stream: &str,
        data: Value,
    ) -> impl Future<Output = Result<u64, Fault>> + MaybeSend;

    fn log_read(
        &self,
        stream: &str,
        after_seq: u64,
        limit: Option<usize>,
    ) -> impl Future<Output = Result<Vec<LogEntry>, Fault>> + MaybeSend;

    fn emit(&self, topic: &str, data: Value) -> impl Future<Output = Result<(), Fault>> + MaybeSend;
}

pub struct GuestStore {
    ctx: PluginCtx,
}

impl GuestStore {
    pub fn new(ctx: PluginCtx) -> Self {
        Self { ctx }
    }

    fn call<Req: Serialize, Res: DeserializeOwned>(
        &self,
        method: &str,
        request: &Req,
    ) -> Result<Res, Fault> {
        Ok(self.ctx.call_json(services::STORAGE, method, request)?)
    }

    fn send<Req: Serialize>(&self, method: &str, request: &Req) -> Result<(), Fault> {
        let payload = Payload::json(request)?;
        self.ctx.call_service(services::STORAGE, method, payload)?;
        Ok(())
    }
}

impl Store for GuestStore {
    async fn kv_get(&self, namespace: &str, key: &str) -> Result<Option<Value>, Fault> {
        let request = KvGetReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        };
        let response: KvGetRes = self.call("kv_get", &request)?;
        Ok(response.value)
    }

    async fn kv_put(&self, namespace: &str, key: &str, value: Value) -> Result<(), Fault> {
        let request = KvPutReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value,
        };
        self.send("kv_put", &request)
    }

    async fn kv_delete(&self, namespace: &str, key: &str) -> Result<(), Fault> {
        let request = KvDeleteReq {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        };
        self.send("kv_delete", &request)
    }

    async fn kv_list(&self, namespace: &str, prefix: &str) -> Result<Vec<KvEntry>, Fault> {
        let request = KvListReq {
            namespace: namespace.to_owned(),
            prefix: prefix.to_owned(),
        };
        let response: KvListRes = self.call("kv_list", &request)?;
        Ok(response.entries)
    }

    async fn log_append(&self, stream: &str, data: Value) -> Result<u64, Fault> {
        let request = LogAppendReq {
            stream: stream.to_owned(),
            data,
            expected_seq: None,
        };
        let response: LogAppendRes = self.call("log_append", &request)?;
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
        let response: LogReadRes = self.call("log_read", &request)?;
        Ok(response.entries)
    }

    async fn emit(&self, topic: &str, data: Value) -> Result<(), Fault> {
        self.ctx.emit_json(topic, &data)?;
        Ok(())
    }
}
use nacho_contracts::file_store::AttachmentMeta;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_kernel::{Context, KernelError, Payload};

const STORAGE_NAMESPACE: &str = "file_store";

pub(crate) async fn put_meta(ctx: &Context, meta: &AttachmentMeta) -> Result<(), KernelError> {
    let value = serde_json::to_value(meta)
        .map_err(|err| KernelError::plugin("serialize_error", err.to_string()))?;
    let req = KvPutReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: meta.id.clone(),
        value,
    };
    ctx.call_service(services::STORAGE, "kv_put", Payload::json(&req)?)
        .await?;
    Ok(())
}

pub(crate) async fn get_meta(ctx: &Context, id: &str) -> Result<AttachmentMeta, KernelError> {
    let req = KvGetReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: id.to_owned(),
    };
    let out = ctx
        .call_service(services::STORAGE, "kv_get", Payload::json(&req)?)
        .await?;
    let res: KvGetRes = out.parse_json()?;
    let Some(value) = res.value else {
        return Err(KernelError::plugin("not_found", format!("unknown file {id}")));
    };
    serde_json::from_value(value)
        .map_err(|err| KernelError::plugin("corrupt_metadata", err.to_string()))
}

pub(crate) async fn delete_meta(ctx: &Context, id: &str) -> Result<(), KernelError> {
    let req = KvDeleteReq {
        namespace: STORAGE_NAMESPACE.to_owned(),
        key: id.to_owned(),
    };
    ctx.call_service(services::STORAGE, "kv_delete", Payload::json(&req)?)
        .await?;
    Ok(())
}

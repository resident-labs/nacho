use nacho_contracts::file_store::AttachmentRef;
use serde_json::Value;

pub(super) fn prompt_attachments(payload: &Value) -> Vec<AttachmentRef> {
    payload
        .get("attachments")
        .and_then(|value| serde_json::from_value::<Vec<AttachmentRef>>(value.clone()).ok())
        .unwrap_or_default()
}

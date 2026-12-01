use nacho_contracts::file_store::{AttachmentRef, ResolveForSessionReq, ResolveForSessionRes};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::services;
use serde_json::Value;

use crate::host::{Host, call_json};

const MAX_INLINE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_INLINE_IMAGES: usize = 10;

pub(super) fn prompt_attachments(payload: &Value) -> Vec<AttachmentRef> {
    payload
        .get("attachments")
        .and_then(|value| serde_json::from_value::<Vec<AttachmentRef>>(value.clone()).ok())
        .unwrap_or_default()
}

pub(super) fn append_suffix(prompt: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        return prompt.to_owned();
    }
    if prompt.is_empty() {
        return suffix.to_owned();
    }
    format!("{prompt}\n\n{suffix}")
}

pub(super) async fn prepare<H: Host>(
    host: &H,
    session_id: &str,
    attachments: &[AttachmentRef],
    supports_vision: bool,
) -> (String, Vec<ImageAttachment>) {
    if attachments.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut entries = Vec::new();
    let mut images = Vec::new();
    for att in attachments {
        let req = ResolveForSessionReq {
            id: att.id.clone(),
            session_id: session_id.to_owned(),
        };
        let Ok(resolved) = call_json::<_, _, ResolveForSessionRes>(
            host,
            services::FILE_STORE,
            "resolve_for_session",
            &req,
        )
        .await
        else {
            continue;
        };
        entries.push(format!(
            "{} ({}, {})",
            resolved.session_path,
            format_bytes(resolved.size_bytes),
            resolved.mime_type
        ));
        if supports_vision
            && images.len() < MAX_INLINE_IMAGES
            && is_vision_mime(&resolved.mime_type)
            && resolved.size_bytes > 0
            && resolved.size_bytes <= MAX_INLINE_IMAGE_BYTES
            && let Some(image) = load_inline_image(&att.id, &resolved)
        {
            images.push(image);
        }
    }
    let suffix = if entries.is_empty() {
        String::new()
    } else {
        format!("[Attachments: {}]", entries.join(", "))
    };
    (suffix, images)
}

fn is_vision_mime(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    )
}

fn load_inline_image(id: &str, resolved: &ResolveForSessionRes) -> Option<ImageAttachment> {
    let bytes = std::fs::read(&resolved.host_path).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_INLINE_IMAGE_BYTES {
        return None;
    }
    Some(ImageAttachment {
        id: id.to_owned(),
        name: resolved.name.clone(),
        mime_type: resolved.mime_type.clone(),
        size_bytes: bytes.len() as u64,
        data_base64: encode_base64(&bytes),
    })
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        let mb = (bytes as f64) / (1024.0 * 1024.0);
        format!("{mb:.1} MB")
    } else if bytes >= 1024 {
        let kb = bytes.div_ceil(1024);
        format!("{kb} KB")
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = usize::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, usize::from);
        let b2 = chunk.get(2).copied().map_or(0, usize::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[(triple >> 18) & 0x3f]));
        out.push(char::from(TABLE[(triple >> 12) & 0x3f]));
        out.push(if chunk.len() > 1 {
            char::from(TABLE[(triple >> 6) & 0x3f])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(TABLE[triple & 0x3f])
        } else {
            '='
        });
    }
    out
}

use nacho_contracts::file_store::{AttachmentRef, ReadBytesRes, ResolveForSessionRes};
use nacho_contracts::llm::ImageAttachment;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::file_store::{ReadBytesReq, ResolveForSessionReq};
#[cfg(any(target_arch = "wasm32", feature = "native"))]
use nacho_contracts::services;

#[cfg(any(target_arch = "wasm32", feature = "native"))]
use crate::host::{Host, call_json};

pub const MAX_INLINE_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_INLINE_IMAGES: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAttachmentInput {
    pub attachment: AttachmentRef,
    pub resolved: Option<ResolveForSessionRes>,
    pub bytes: Option<ReadBytesRes>,
}

pub fn format_file_size(bytes: u64) -> String {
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

pub fn append_attachment_suffix(text: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        return text.to_owned();
    }
    if text.is_empty() {
        return suffix.to_owned();
    }
    format!("{text}\n\n{suffix}")
}

pub fn normalized_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

pub fn is_inline_image_mime(mime: &str) -> bool {
    matches!(
        normalized_mime(mime).to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
    )
}

pub fn needs_inline_image_bytes(
    resolved: &ResolveForSessionRes,
    supports_vision: bool,
    current_images: usize,
) -> bool {
    supports_vision
        && current_images < MAX_INLINE_IMAGES
        && !resolved.session_path.trim().is_empty()
        && is_inline_image_mime(&resolved.mime_type)
        && resolved.size_bytes > 0
        && resolved.size_bytes <= MAX_INLINE_IMAGE_BYTES
}

pub fn resolve_turn_attachments(
    items: &[ResolvedAttachmentInput],
    supports_vision: bool,
    existing_images: usize,
) -> (String, Vec<ImageAttachment>) {
    if items.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut entries = Vec::new();
    let mut images = Vec::new();
    for item in items {
        let Some(resolved) = item
            .resolved
            .as_ref()
            .filter(|res| !res.session_path.trim().is_empty())
        else {
            entries.push(format!(
                "{} ({}, {}, not readable here)",
                item.attachment.name,
                format_file_size(item.attachment.size_bytes),
                item.attachment.mime_type
            ));
            continue;
        };
        if let Some(image) =
            inline_image(item, resolved, supports_vision, existing_images + images.len())
        {
            images.push(image);
            continue;
        }
        entries.push(format!(
            "{} ({}, {})",
            resolved.session_path,
            format_file_size(resolved.size_bytes),
            resolved.mime_type
        ));
    }
    let suffix = if entries.is_empty() {
        String::new()
    } else {
        format!("[Attachments: {}]", entries.join(", "))
    };
    (suffix, images)
}

fn inline_image(
    item: &ResolvedAttachmentInput,
    resolved: &ResolveForSessionRes,
    supports_vision: bool,
    current_images: usize,
) -> Option<ImageAttachment> {
    if !needs_inline_image_bytes(resolved, supports_vision, current_images) {
        return None;
    }
    let data = item.bytes.as_ref()?;
    if data.size_bytes == 0
        || data.size_bytes > MAX_INLINE_IMAGE_BYTES
        || data.bytes_base64.is_empty()
    {
        return None;
    }
    Some(ImageAttachment {
        id: item.attachment.id.clone(),
        name: resolved.name.clone(),
        mime_type: normalized_mime(&resolved.mime_type).to_owned(),
        size_bytes: data.size_bytes,
        data_base64: data.bytes_base64.clone(),
    })
}

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub(crate) async fn resolve<H: Host>(
    host: &H,
    session_id: &str,
    attachments: Vec<AttachmentRef>,
    supports_vision: bool,
    existing_images: usize,
) -> (String, Vec<ImageAttachment>) {
    if attachments.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut items = Vec::with_capacity(attachments.len());
    let mut planned_images = existing_images;
    for attachment in attachments {
        let resolved = resolve_one(host, session_id, &attachment.id).await;
        let bytes = match &resolved {
            Some(res) if needs_inline_image_bytes(res, supports_vision, planned_images) => {
                let loaded = read_one(host, &attachment.id).await;
                if loaded.as_ref().is_some_and(|b| {
                    b.size_bytes > 0
                        && b.size_bytes <= MAX_INLINE_IMAGE_BYTES
                        && !b.bytes_base64.is_empty()
                }) {
                    planned_images += 1;
                }
                loaded
            }
            _ => None,
        };
        items.push(ResolvedAttachmentInput {
            attachment,
            resolved,
            bytes,
        });
    }
    resolve_turn_attachments(&items, supports_vision, existing_images)
}

#[cfg(any(target_arch = "wasm32", feature = "native"))]
pub(crate) fn append(text: &mut String, suffix: &str) {
    if !suffix.is_empty() {
        *text = append_attachment_suffix(text, suffix);
    }
}

#[cfg(any(target_arch = "wasm32", feature = "native"))]
async fn resolve_one<H: Host>(
    host: &H,
    session_id: &str,
    id: &str,
) -> Option<ResolveForSessionRes> {
    let req = ResolveForSessionReq {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
    };
    call_json(host, services::FILE_STORE, "resolve_for_session", &req)
        .await
        .ok()
}

#[cfg(any(target_arch = "wasm32", feature = "native"))]
async fn read_one<H: Host>(host: &H, id: &str) -> Option<ReadBytesRes> {
    let req = ReadBytesReq {
        id: id.to_owned(),
        max_bytes: MAX_INLINE_IMAGE_BYTES,
    };
    call_json(host, services::FILE_STORE, "read_bytes", &req)
        .await
        .ok()
}

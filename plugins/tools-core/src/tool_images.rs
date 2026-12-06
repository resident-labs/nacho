use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::llm::ImageAttachment;

pub const MAX_TOOL_RESULT_IMAGES: usize = 4;
pub const MAX_TOOL_RESULT_IMAGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOOL_RESULT_TOTAL_IMAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOOL_IMAGE_ID_BYTES: usize = 128;
pub const MAX_TOOL_IMAGE_NAME_BYTES: usize = 256;
pub const MAX_TOOL_IMAGE_BASE64_BYTES: usize = MAX_TOOL_RESULT_IMAGE_BYTES.div_ceil(3) * 4;

pub fn canonical_image_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    match base.to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

pub fn validate_tool_images(images: &mut [ImageAttachment]) -> Result<(), String> {
    if images.len() > MAX_TOOL_RESULT_IMAGES {
        return Err(format!(
            "tool returned too many images (max {MAX_TOOL_RESULT_IMAGES})"
        ));
    }
    let mut total_bytes: usize = 0;
    for image in images.iter_mut() {
        let decoded_len = validate_one(image)?;
        total_bytes = total_bytes.saturating_add(decoded_len);
        if total_bytes > MAX_TOOL_RESULT_TOTAL_IMAGE_BYTES {
            return Err("tool images exceed 4 MiB total decoded size limit".to_owned());
        }
    }
    Ok(())
}

fn validate_one(image: &mut ImageAttachment) -> Result<usize, String> {
    let id = image.id.trim();
    if id.is_empty() || id.len() > MAX_TOOL_IMAGE_ID_BYTES {
        return Err("tool image id is empty or exceeds maximum length".to_owned());
    }
    let name = image.name.trim();
    if name.is_empty() || name.len() > MAX_TOOL_IMAGE_NAME_BYTES {
        return Err("tool image name is empty or exceeds maximum length".to_owned());
    }
    let Some(mime) = canonical_image_mime(&image.mime_type) else {
        return Err("tool image has unsupported mime_type".to_owned());
    };
    let encoded = image.data_base64.as_str();
    if encoded.is_empty() || encoded.len() > MAX_TOOL_IMAGE_BASE64_BYTES {
        return Err("tool image base64 payload is empty or exceeds size limit".to_owned());
    }
    let decoded = STANDARD
        .decode(encoded.as_bytes())
        .map_err(|_| "tool image contains invalid base64 data".to_owned())?;
    if decoded.is_empty() || decoded.len() > MAX_TOOL_RESULT_IMAGE_BYTES {
        return Err("tool image decoded size is empty or exceeds 2 MiB limit".to_owned());
    }
    if !matches_magic_bytes(mime, &decoded) {
        return Err("tool image bytes do not match declared mime_type".to_owned());
    }
    image.id = id.to_owned();
    image.name = name.to_owned();
    image.mime_type = mime.to_owned();
    image.size_bytes = decoded.len() as u64;
    Ok(decoded.len())
}

fn matches_magic_bytes(canonical_mime: &str, bytes: &[u8]) -> bool {
    match canonical_mime {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

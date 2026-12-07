
use base64::{Engine as _, engine::general_purpose::STANDARD};
use nacho_contracts::llm::ImageAttachment;

use crate::host::HostError;

pub const MAX_TOOL_RESULT_IMAGES: usize = 4;
pub const MAX_TOOL_IMAGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOOL_IMAGES_TOTAL_BYTES: usize = 4 * 1024 * 1024;

const MAX_ENCODED_LEN: usize = 2_796_204;

pub(crate) fn validate_tool_images(
    images: &[ImageAttachment],
) -> Result<Vec<ImageAttachment>, HostError> {
    if images.len() > MAX_TOOL_RESULT_IMAGES {
        return Err(invalid("too many images in tool result"));
    }
    let mut checked = Vec::with_capacity(images.len());
    let mut total: usize = 0;
    for (index, image) in images.iter().enumerate() {
        let decoded = decode_image(image, index)?;
        let mime = sniffed_mime(&decoded).ok_or_else(|| invalid("unsupported image data"))?;
        if normalized_mime(&image.mime_type) != mime {
            return Err(invalid("image mime type does not match its contents"));
        }
        total = total.saturating_add(decoded.len());
        if total > MAX_TOOL_IMAGES_TOTAL_BYTES {
            return Err(invalid("tool result images exceed the total size limit"));
        }
        checked.push(ImageAttachment {
            id: image.id.clone(),
            name: image.name.clone(),
            mime_type: mime.to_owned(),
            size_bytes: decoded.len() as u64,
            data_base64: image.data_base64.clone(),
        });
    }
    Ok(checked)
}

fn decode_image(image: &ImageAttachment, index: usize) -> Result<Vec<u8>, HostError> {
    if image.data_base64.len() > MAX_ENCODED_LEN {
        return Err(invalid("image exceeds the per-image size limit"));
    }
    let decoded = STANDARD.decode(image.data_base64.as_bytes()).map_err(|_| {
        invalid("image data is not valid base64")
    })?;
    if decoded.len() > MAX_TOOL_IMAGE_BYTES {
        return Err(invalid("image exceeds the per-image size limit"));
    }
    if decoded.is_empty() {
        return Err(invalid(&format!("image {index} is empty")));
    }
    Ok(decoded)
}

fn sniffed_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        Some("image/png")
    } else if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        Some("image/jpeg")
    } else if bytes.len() >= 6 && (bytes[..6] == *b"GIF87a" || bytes[..6] == *b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12
        && bytes[..4] == *b"RIFF"
        && bytes[8..12] == *b"WEBP"
    {
        Some("image/webp")
    } else {
        None
    }
}

fn normalized_mime(mime: &str) -> String {
    let base = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    if base == "image/jpg" {
        "image/jpeg".to_owned()
    } else {
        base
    }
}

fn invalid(message: &str) -> HostError {
    HostError::new("invalid_tool_images", message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X1: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII=";

    fn image(mime_type: &str, data_base64: &str) -> ImageAttachment {
        ImageAttachment {
            id: "img-1".to_owned(),
            name: "shot.png".to_owned(),
            mime_type: mime_type.to_owned(),
            size_bytes: 0,
            data_base64: data_base64.to_owned(),
        }
    }

    fn png_bytes() -> Vec<u8> {
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.resize(64, 0);
        bytes
    }

    #[test]
    fn accepts_png_and_derives_size() {
        let checked = validate_tool_images(&[image("image/png", PNG_1X1)]).expect("valid png");
        assert_eq!(checked.len(), 1);
        assert_eq!(checked[0].mime_type, "image/png");
        assert_eq!(checked[0].size_bytes, 68);
    }

    #[test]
    fn normalizes_jpg_mime_and_keeps_declared_name() {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        bytes.extend_from_slice(b"JFIF\0");
        let encoded = STANDARD.encode(&bytes);
        let checked =
            validate_tool_images(&[image("image/jpg; charset=binary", &encoded)]).expect("jpeg");
        assert_eq!(checked[0].mime_type, "image/jpeg");
        assert_eq!(checked[0].size_bytes, bytes.len() as u64);
        assert_eq!(checked[0].name, "shot.png");
    }

    #[test]
    fn accepts_gif_and_webp_signatures() {
        let gif = STANDARD.encode(b"GIF89a\x01\x00\x01\x00\x80\x00\x00");
        let checked = validate_tool_images(&[image("image/gif", &gif)]).expect("gif");
        assert_eq!(checked[0].mime_type, "image/gif");

        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(b"WEBP");
        let encoded = STANDARD.encode(&webp);
        let checked = validate_tool_images(&[image("image/webp", &encoded)]).expect("webp");
        assert_eq!(checked[0].mime_type, "image/webp");
    }

    #[test]
    fn rejects_mismatched_mime() {
        let error = validate_tool_images(&[image("image/jpeg", PNG_1X1)]).expect_err("mismatch");
        assert_eq!(error.code, "invalid_tool_images");
        assert!(!error.message.contains("iVBOR"));
    }

    #[test]
    fn rejects_unknown_magic_and_bad_base64() {
        let encoded = STANDARD.encode(b"not an image at all");
        assert!(validate_tool_images(&[image("image/png", &encoded)]).is_err());
        assert!(validate_tool_images(&[image("image/png", "%%%not-base64%%%")]).is_err());
        assert!(validate_tool_images(&[image("image/png", "")]).is_err());
    }

    #[test]
    fn rejects_more_than_four_images() {
        let images = vec![image("image/png", PNG_1X1); 5];
        assert!(validate_tool_images(&images).is_err());
    }

    #[test]
    fn rejects_oversized_encoded_payload_without_decoding() {
        let huge = "A".repeat(MAX_ENCODED_LEN + 4);
        let error = validate_tool_images(&[image("image/png", &huge)]).expect_err("oversized");
        assert_eq!(error.code, "invalid_tool_images");
    }

    #[test]
    fn rejects_image_over_two_mib_decoded() {
        let mut bytes = png_bytes();
        bytes.resize(MAX_TOOL_IMAGE_BYTES + 1, 0);
        let encoded = STANDARD.encode(&bytes);
        assert!(validate_tool_images(&[image("image/png", &encoded)]).is_err());
    }

    #[test]
    fn rejects_total_over_four_mib() {
        let mut bytes = png_bytes();
        bytes.resize(1_500_000, 0);
        let encoded = STANDARD.encode(&bytes);
        let images = vec![
            image("image/png", &encoded),
            image("image/png", &encoded),
            image("image/png", &encoded),
        ];
        assert!(validate_tool_images(&images).is_err());
    }
}

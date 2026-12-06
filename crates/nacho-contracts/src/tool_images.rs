use crate::llm::ImageAttachment;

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
    let decoded_len = decode_base64_len(encoded)
        .ok_or_else(|| "tool image contains invalid base64 data".to_owned())?;
    if decoded_len == 0 || decoded_len > MAX_TOOL_RESULT_IMAGE_BYTES {
        return Err("tool image decoded size is empty or exceeds 2 MiB limit".to_owned());
    }
    image.id = id.to_owned();
    image.name = name.to_owned();
    image.mime_type = mime.to_owned();
    image.size_bytes = decoded_len as u64;
    Ok(decoded_len)
}

fn decode_base64_len(encoded: &str) -> Option<usize> {
    let bytes = encoded.as_bytes();
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if chunks.is_empty() || !remainder.is_empty() {
        return None;
    }
    let last_index = chunks.len() - 1;
    let mut total = 0usize;
    for (index, chunk) in chunks.iter().enumerate() {
        let is_last = index == last_index;
        total += decode_chunk_len(chunk, is_last)?;
    }
    Some(total)
}

fn decode_chunk_len(chunk: &[u8; 4], is_last: bool) -> Option<usize> {
    let _v0 = base64_sextet(chunk[0])?;
    let v1 = base64_sextet(chunk[1])?;
    if chunk[2] == b'=' {
        if !is_last || chunk[3] != b'=' || (v1 & 0x0f) != 0 {
            return None;
        }
        return Some(1);
    }
    let v2 = base64_sextet(chunk[2])?;
    if chunk[3] == b'=' {
        if !is_last || (v2 & 0x03) != 0 {
            return None;
        }
        return Some(2);
    }
    let _v3 = base64_sextet(chunk[3])?;
    Some(3)
}

fn base64_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn sample(data_base64: &str) -> ImageAttachment {
        ImageAttachment {
            id: " img_1 ".to_owned(),
            name: " shot.jpg ".to_owned(),
            mime_type: "image/jpg; charset=binary".to_owned(),
            size_bytes: 999_999,
            data_base64: data_base64.to_owned(),
        }
    }

    #[test]
    fn canonicalizes_mime_and_overwrites_size_bytes() {
        let mut images = vec![sample("aGVsbG8gcG5n")];
        validate_tool_images(&mut images).expect("valid image");
        assert_eq!(images[0].id, "img_1");
        assert_eq!(images[0].name, "shot.jpg");
        assert_eq!(images[0].mime_type, "image/jpeg");
        assert_eq!(images[0].size_bytes, 9);

        let mut one_pad = vec![sample("aGVsbG8=")];
        validate_tool_images(&mut one_pad).expect("1-pad valid");
        assert_eq!(one_pad[0].size_bytes, 5);

        let mut two_pad = vec![sample("YQ==")];
        validate_tool_images(&mut two_pad).expect("2-pad valid");
        assert_eq!(two_pad[0].size_bytes, 1);
    }

    #[test]
    fn rejects_invalid_base64_without_echoing_payload() {
        for bad in [
            "NOT_BASE64_SECRET_MARKER!!!",
            "YQ==YQ==",
            "Y===",
            "AB==",
            "abc",
        ] {
            let mut images = vec![sample(bad)];
            let err = validate_tool_images(&mut images).expect_err("must reject");
            assert!(!err.contains("SECRET_MARKER"));
        }
    }

    #[test]
    fn rejects_count_and_size_overflows() {
        let tiny = "aGVsbG8=";
        let mut too_many = vec![
            sample(tiny),
            sample(tiny),
            sample(tiny),
            sample(tiny),
            sample(tiny),
        ];
        assert!(validate_tool_images(&mut too_many).is_err());

        let over_single = "AAAA".repeat(699_051);
        let mut big = vec![sample(&over_single)];
        assert!(validate_tool_images(&mut big).is_err());

        let near_two_mib = "AAAA".repeat(699_050);
        let mut over_total = vec![sample(&near_two_mib), sample(&near_two_mib), sample(tiny)];
        assert!(validate_tool_images(&mut over_total).is_err());
    }
}

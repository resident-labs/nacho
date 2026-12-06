use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::tools::InvokeToolRes;
use nacho_contracts::topics;
use serde_json::json;

use crate::host::decode;
use crate::tool_images::MAX_TOOL_RESULT_IMAGE_BYTES;

use super::{FakeHost, call, register};

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
const JPEG_1X1_B64: &str = "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==";
const GIF_1X1_B64: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const WEBP_1X1_B64: &str = "UklGRhIAAABXRUJQVlA4TAYAAAAvAAAAAAfQ//73v/+BiOh/AAA=";

fn invoke_res(host: &FakeHost, tool_name: &str) -> InvokeToolRes {
    let value = call(
        host,
        "invoke",
        json!({ "session_id": "s1", "tool_name": tool_name, "arguments": {} }),
    )
    .unwrap();
    decode(value).unwrap()
}

fn image_json(id: &str, mime: &str, size_bytes: u64, data_base64: &str) -> serde_json::Value {
    json!({
        "id": id,
        "name": "shot.img",
        "mime_type": mime,
        "size_bytes": size_bytes,
        "data_base64": data_base64
    })
}

fn png_payload_of_len(byte_len: usize) -> String {
    let mut bytes = vec![0u8; byte_len];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    STANDARD.encode(bytes)
}

#[test]
fn valid_tool_images_canonicalize_mime_verify_magic_and_overwrite_size_bytes() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "snap", "service.img_ok");
    host.set_custom_response(
        "service.img_ok",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [
                image_json("img_jpg", "image/jpg; charset=binary", 999_999, JPEG_1X1_B64),
                image_json("img_png", "image/png", 1, PNG_1X1_B64),
                image_json("img_gif", "image/gif", 1, GIF_1X1_B64),
                image_json("img_webp", "image/webp", 1, WEBP_1X1_B64)
            ]
        }),
    );

    let decoded = invoke_res(&host, "snap");
    assert!(decoded.ok);
    assert_eq!(decoded.images.len(), 4);
    assert_eq!(decoded.images[0].mime_type, "image/jpeg");
    assert_eq!(
        decoded.images[0].size_bytes,
        STANDARD.decode(JPEG_1X1_B64).unwrap().len() as u64
    );
    assert_eq!(decoded.images[1].mime_type, "image/png");
    assert_eq!(
        decoded.images[1].size_bytes,
        STANDARD.decode(PNG_1X1_B64).unwrap().len() as u64
    );
    assert_eq!(decoded.images[2].mime_type, "image/gif");
    assert_eq!(decoded.images[3].mime_type, "image/webp");
}

#[test]
fn rejects_non_image_bytes_and_mime_header_mismatch() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "fake_jpg", "service.fake_jpg");
    host.set_custom_response(
        "service.fake_jpg",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [image_json("img_1", "image/jpeg", 5, "aGVsbG8=")]
        }),
    );
    let fake = invoke_res(&host, "fake_jpg");
    assert!(!fake.ok);
    assert!(fake.images.is_empty());
    assert!(fake.output.contains("invalid_tool_images"));

    register(&host, "plugin.img", "wrong_mime", "service.wrong_mime");
    host.set_custom_response(
        "service.wrong_mime",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [image_json("img_2", "image/jpeg", 68, PNG_1X1_B64)]
        }),
    );
    let mismatch = invoke_res(&host, "wrong_mime");
    assert!(!mismatch.ok);
    assert!(mismatch.images.is_empty());
    assert!(mismatch.output.contains("invalid_tool_images"));
}

#[test]
fn malformed_base64_is_rejected_without_echoing_payload() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "bad_b64", "service.img_bad_b64");
    host.set_custom_response(
        "service.img_bad_b64",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [image_json("img_1", "image/png", 10, "SENTINEL_BAD_BASE64!!!")]
        }),
    );

    let res = invoke_res(&host, "bad_b64");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));
    assert!(!res.output.contains("SENTINEL_BAD_BASE64"));
}

#[test]
fn malformed_images_shape_never_echoes_on_external_pre_invoke_or_compute() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "bad_shape", "service.img_bad_shape");
    host.set_custom_response(
        "service.img_bad_shape",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": "SENTINEL_EXTERNAL_RAW_BLOB"
        }),
    );
    let external = invoke_res(&host, "bad_shape");
    assert!(!external.ok);
    assert!(external.images.is_empty());
    assert!(external.output.contains("invalid_tool_images"));
    assert!(!external.output.contains("SENTINEL_EXTERNAL_RAW_BLOB"));

    let pre_invoke_host = FakeHost::with_emit_hook(|topic, mut data| {
        if topic == topics::TOOLS_PRE_INVOKE {
            data["result"] = json!({
                "ok": true,
                "summary": "intercepted",
                "output": "ok",
                "images": "SENTINEL_PRE_INVOKE_RAW_BLOB"
            });
        }
        Ok(data)
    });
    let pre_invoke = invoke_res(&pre_invoke_host, "read_file");
    assert!(!pre_invoke.ok);
    assert!(pre_invoke.images.is_empty());
    assert!(pre_invoke.output.contains("invalid_tool_images"));
    assert!(!pre_invoke.output.contains("SENTINEL_PRE_INVOKE_RAW_BLOB"));

    let compute_host = FakeHost::new();
    compute_host.set_compute_raw_response(json!({
        "ok": true,
        "summary": "computed",
        "output": "ok",
        "images": "SENTINEL_COMPUTE_RAW_BLOB"
    }));
    let compute = invoke_res(&compute_host, "read_file");
    assert!(!compute.ok);
    assert!(compute.images.is_empty());
    assert!(compute.output.contains("invalid_tool_images"));
    assert!(!compute.output.contains("SENTINEL_COMPUTE_RAW_BLOB"));
}

#[test]
fn rejects_count_per_image_and_total_byte_overflows() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "too_many", "service.img_many");
    host.set_custom_response(
        "service.img_many",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [
                image_json("i1", "image/png", 68, PNG_1X1_B64),
                image_json("i2", "image/png", 68, PNG_1X1_B64),
                image_json("i3", "image/png", 68, PNG_1X1_B64),
                image_json("i4", "image/png", 68, PNG_1X1_B64),
                image_json("i5", "image/png", 68, PNG_1X1_B64)
            ]
        }),
    );
    let res = invoke_res(&host, "too_many");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));

    register(&host, "plugin.img", "too_big", "service.img_big");
    let over_single = png_payload_of_len(MAX_TOOL_RESULT_IMAGE_BYTES + 1);
    host.set_custom_response(
        "service.img_big",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [image_json("i1", "image/png", 1, &over_single)]
        }),
    );
    let res = invoke_res(&host, "too_big");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));

    register(&host, "plugin.img", "too_much_total", "service.img_total");
    let two_mib = png_payload_of_len(MAX_TOOL_RESULT_IMAGE_BYTES);
    host.set_custom_response(
        "service.img_total",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [
                image_json("i1", "image/png", 1, &two_mib),
                image_json("i2", "image/png", 1, &two_mib),
                image_json("i3", "image/png", 68, PNG_1X1_B64)
            ]
        }),
    );
    let res = invoke_res(&host, "too_much_total");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));
}

#[test]
fn legacy_non_image_json_return_is_preserved() {
    let host = FakeHost::new();
    register(&host, "plugin.legacy", "legacy_tool", "service.legacy");
    host.set_custom_response("service.legacy", json!({ "status": "ok", "count": 3 }));

    let decoded = invoke_res(&host, "legacy_tool");
    assert!(decoded.ok);
    assert!(decoded.images.is_empty());
    assert!(decoded.output.contains("\"status\":\"ok\""));
    assert!(decoded.output.contains("\"count\":3"));
}

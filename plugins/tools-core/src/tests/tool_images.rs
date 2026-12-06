use nacho_contracts::tools::InvokeToolRes;
use serde_json::json;

use crate::host::decode;

use super::{FakeHost, call, register};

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
        "name": "shot.png",
        "mime_type": mime,
        "size_bytes": size_bytes,
        "data_base64": data_base64
    })
}

#[test]
fn valid_tool_image_canonicalizes_mime_and_overwrites_spoofed_size_bytes() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "snap", "service.img_ok");
    host.set_custom_response(
        "service.img_ok",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [image_json("img_1", "image/jpg", 999_999, "aGVsbG8=")]
        }),
    );

    let decoded = invoke_res(&host, "snap");
    assert!(decoded.ok);
    assert_eq!(decoded.images.len(), 1);
    assert_eq!(decoded.images[0].mime_type, "image/jpeg");
    assert_eq!(decoded.images[0].size_bytes, 5);
    assert_eq!(decoded.images[0].data_base64, "aGVsbG8=");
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
            "images": [image_json("img_1", "image/png", 10, "SECRET_BAD_BASE64!!!")]
        }),
    );

    let res = invoke_res(&host, "bad_b64");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));
    assert!(!res.output.contains("SECRET_BAD_BASE64"));
}

#[test]
fn malformed_images_shape_never_falls_back_to_stringified_output() {
    let host = FakeHost::new();
    register(&host, "plugin.img", "bad_shape", "service.img_bad_shape");
    host.set_custom_response(
        "service.img_bad_shape",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [{ "data_base64": "SECRET_RAW_PAYLOAD_DO_NOT_ECHO" }]
        }),
    );

    let res = invoke_res(&host, "bad_shape");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));
    assert!(!res.output.contains("SECRET_RAW_PAYLOAD_DO_NOT_ECHO"));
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
                image_json("i1", "image/png", 5, "aGVsbG8="),
                image_json("i2", "image/png", 5, "aGVsbG8="),
                image_json("i3", "image/png", 5, "aGVsbG8="),
                image_json("i4", "image/png", 5, "aGVsbG8="),
                image_json("i5", "image/png", 5, "aGVsbG8=")
            ]
        }),
    );
    let res = invoke_res(&host, "too_many");
    assert!(!res.ok);
    assert!(res.images.is_empty());
    assert!(res.output.contains("invalid_tool_images"));

    register(&host, "plugin.img", "too_big", "service.img_big");
    let over_single = "AAAA".repeat(699_051);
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
    let near_two_mib = "AAAA".repeat(699_050);
    host.set_custom_response(
        "service.img_total",
        json!({
            "ok": true,
            "summary": "captured",
            "output": "ok",
            "images": [
                image_json("i1", "image/png", 1, &near_two_mib),
                image_json("i2", "image/png", 1, &near_two_mib),
                image_json("i3", "image/png", 5, "aGVsbG8=")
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

#![allow(clippy::unwrap_used, clippy::expect_used)]

use nacho_contracts::agent::{PreModelMessage, SteerRes};
use nacho_contracts::file_store::{AttachmentRef, ReadBytesRes, ResolveForSessionRes};
use nacho_contracts::services;
use serde_json::json;

use super::{FakeHost, block_on, decode, request, requests, response};
use crate::attachments::{
    MAX_INLINE_IMAGE_BYTES, MAX_INLINE_IMAGES, ResolvedAttachmentInput, append_attachment_suffix,
    format_file_size, is_inline_image_mime, needs_inline_image_bytes, normalized_mime,
    resolve_turn_attachments,
};
use crate::{api, driver, store};

fn att(id: &str, name: &str, mime: &str, size_bytes: u64) -> AttachmentRef {
    AttachmentRef {
        id: id.to_owned(),
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        size_bytes,
    }
}

fn seed_file(host: &FakeHost, file: &AttachmentRef, b64: Option<&str>) {
    host.file_store_resolved.lock().unwrap().insert(
        file.id.clone(),
        ResolveForSessionRes {
            session_path: Some(format!("/files/{}", file.name)),
            name: file.name.clone(),
            mime_type: file.mime_type.clone(),
            size_bytes: file.size_bytes,
        },
    );
    if let Some(encoded) = b64 {
        host.file_store_bytes.lock().unwrap().insert(
            file.id.clone(),
            ReadBytesRes {
                bytes_base64: encoded.to_owned(),
                size_bytes: file.size_bytes,
            },
        );
    }
}

fn seed_remote_file(host: &FakeHost, file: &AttachmentRef, b64: Option<&str>) {
    host.file_store_resolved.lock().unwrap().insert(
        file.id.clone(),
        ResolveForSessionRes {
            session_path: None,
            name: file.name.clone(),
            mime_type: file.mime_type.clone(),
            size_bytes: file.size_bytes,
        },
    );
    if let Some(encoded) = b64 {
        host.file_store_bytes.lock().unwrap().insert(
            file.id.clone(),
            ReadBytesRes {
                bytes_base64: encoded.to_owned(),
                size_bytes: file.size_bytes,
            },
        );
    }
}

#[test]
fn format_file_size_mime_and_suffix_helpers() {
    assert_eq!(format_file_size(0), "0 B");
    assert_eq!(format_file_size(512), "512 B");
    assert_eq!(format_file_size(1024), "1 KB");
    assert_eq!(format_file_size(1025), "2 KB");
    assert_eq!(format_file_size(5 * 1024 + 100), "6 KB");
    assert_eq!(format_file_size(1024 * 1024), "1.0 MB");

    assert_eq!(normalized_mime("image/png; charset=binary"), "image/png");
    assert!(is_inline_image_mime("IMAGE/JPEG; quality=90"));
    assert!(!is_inline_image_mime("application/pdf"));

    assert_eq!(append_attachment_suffix("hi", ""), "hi");
    assert_eq!(
        append_attachment_suffix("", "[Attachments: a]"),
        "[Attachments: a]"
    );
    assert_eq!(
        append_attachment_suffix("hi", "[Attachments: a]"),
        "hi\n\n[Attachments: a]"
    );
}

#[test]
fn pure_resolve_turn_attachments_applies_caps_and_unresolved_fallback() {
    let small = ResolveForSessionRes {
        session_path: Some("/files/a.png".to_owned()),
        name: "a.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 10,
    };
    let small_ref = att("att_1", "a.png", "image/png", 10);
    assert!(needs_inline_image_bytes(&small_ref, true, 0));
    assert!(!needs_inline_image_bytes(&small_ref, false, 0));
    assert!(!needs_inline_image_bytes(&small_ref, true, MAX_INLINE_IMAGES));

    let items = vec![
        ResolvedAttachmentInput {
            attachment: att("att_1", "a.png", "image/png", 10),
            resolved: Some(small),
            bytes: Some(ReadBytesRes {
                bytes_base64: "AAAA".to_owned(),
                size_bytes: 10,
            }),
        },
        ResolvedAttachmentInput {
            attachment: att("att_2", "missing.txt", "text/plain", 42),
            resolved: None,
            bytes: None,
        },
    ];
    let (suffix, images) = resolve_turn_attachments(&items, false, 0);
    assert!(images.is_empty());
    assert_eq!(
        suffix,
        "[Attachments: /files/a.png (10 B, image/png), missing.txt (id: att_2, 42 B, text/plain)]"
    );
}

#[test]
fn run_turn_inlines_vision_image_and_formats_non_image_and_missing_files() {
    let host = FakeHost::default();
    let img = att("att_img", "shot.png", "image/png; charset=binary", 8);
    let pdf = att("att_pdf", "report.pdf", "application/pdf", 2048);
    seed_file(&host, &img, Some("iVBORw=="));
    seed_file(&host, &pdf, None);
    host.completions
        .lock()
        .unwrap()
        .push_back(response("done", Vec::new()));

    let mut req = request(4, None);
    req.supports_vision = Some(true);
    req.attachments = vec![
        img,
        pdf,
        att("att_missing", "gone.txt", "text/plain", 42),
    ];
    block_on(driver::run_turn(&host, req)).unwrap();

    let sent = requests(&host)[0]
        .messages
        .iter()
        .find(|m| m.role == "user")
        .unwrap()
        .clone();
    assert_eq!(sent.images.len(), 1);
    assert_eq!(sent.images[0].id, "att_img");
    assert_eq!(sent.images[0].mime_type, "image/png");
    assert_eq!(sent.images[0].data_base64, "iVBORw==");
    assert_eq!(
        sent.content,
        "hello\n\n[Attachments: /files/report.pdf (2 KB, application/pdf), gone.txt (id: att_missing, 42 B, text/plain)]"
    );
    let calls = host.file_store_calls.lock().unwrap();
    assert!(!calls.iter().any(|(m, id)| m == "read_bytes" && id == "att_pdf"));
}

#[test]
fn run_turn_inlines_vision_image_for_store_without_session_path() {
    let host = FakeHost::default();
    let img = att("att_img", "shot.png", "image/png", 8);
    let doc = att("att_doc", "notes.txt", "text/plain", 12);
    seed_remote_file(&host, &doc, None);
    host.file_store_bytes.lock().unwrap().insert(
        img.id.clone(),
        ReadBytesRes {
            bytes_base64: "iVBORw==".to_owned(),
            size_bytes: 8,
        },
    );
    host.completions
        .lock()
        .unwrap()
        .push_back(response("done", Vec::new()));

    let mut req = request(4, None);
    req.supports_vision = Some(true);
    req.attachments = vec![img, doc];
    block_on(driver::run_turn(&host, req)).unwrap();

    let sent = requests(&host)[0]
        .messages
        .iter()
        .find(|m| m.role == "user")
        .unwrap()
        .clone();
    assert_eq!(sent.images.len(), 1);
    assert_eq!(sent.images[0].id, "att_img");
    assert_eq!(
        sent.content,
        "hello\n\n[Attachments: notes.txt (id: att_doc, 12 B, text/plain)]"
    );
    let calls = host.file_store_calls.lock().unwrap();
    assert!(!calls.iter().any(|(m, id)| m == "resolve_for_session" && id == "att_img"));
}

#[test]
fn run_turn_respects_non_vision_size_cap_and_image_count_cap() {
    let host = FakeHost::default();
    let big = att("att_big", "big.png", "image/png", MAX_INLINE_IMAGE_BYTES + 1);
    seed_file(&host, &big, Some("AAAA"));
    let mut small = Vec::new();
    for idx in 0..=MAX_INLINE_IMAGES {
        let item = att(&format!("att_{idx}"), &format!("img_{idx}.png"), "image/png", 16);
        seed_file(&host, &item, Some("BBBB"));
        small.push(item);
    }
    host.completions
        .lock()
        .unwrap()
        .extend([response("ok1", Vec::new()), response("ok2", Vec::new())]);

    let mut no_vision = request(4, None);
    no_vision.supports_vision = Some(false);
    no_vision.attachments = vec![small[0].clone()];
    block_on(driver::run_turn(&host, no_vision)).unwrap();
    let first_msg = requests(&host)[0]
        .messages
        .iter()
        .find(|m| m.role == "user")
        .unwrap()
        .clone();
    assert!(first_msg.images.is_empty());
    assert!(first_msg.content.contains("/files/img_0.png (16 B, image/png)"));

    let mut capped = request(4, None);
    capped.supports_vision = Some(true);
    capped.attachments.push(big);
    capped.attachments.extend(small);
    block_on(driver::run_turn(&host, capped)).unwrap();
    let second_msg = requests(&host)[1].messages.last().unwrap().clone();
    assert_eq!(second_msg.images.len(), MAX_INLINE_IMAGES);
    assert!(second_msg.content.contains("/files/big.png"));
    assert!(second_msg.content.contains(&format!("/files/img_{MAX_INLINE_IMAGES}.png")));
}

#[test]
fn steer_queues_refs_and_pre_model_resolves_and_consumes_them() {
    let host = FakeHost::default();
    let steer_att = att("att_steer", "s.png", "image/png", 4);
    let hook_att = att("att_hook", "h.txt", "text/plain", 12);
    seed_file(&host, &steer_att, Some("AAAA"));
    seed_file(&host, &hook_att, None);

    let steer_val = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({
            "session_id": "session",
            "content": "",
            "attachments": [steer_att]
        }),
    ))
    .unwrap();
    let steer_res: SteerRes = decode(steer_val).unwrap();
    assert_eq!(steer_res.queued, 1);
    assert!(host.file_store_calls.lock().unwrap().is_empty());

    host.pre_model_inject.lock().unwrap().push_back(vec![PreModelMessage {
        content: "check this".to_owned(),
        images: Vec::new(),
        attachments: vec![hook_att],
        visible: true,
        expire_on_compact: false,
        continuation: Default::default(),
    }]);
    host.completions
        .lock()
        .unwrap()
        .push_back(response("ok", Vec::new()));

    block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert!(block_on(store::drain_steer(&host, "session")).unwrap().is_empty());
    let msgs = &requests(&host)[0].messages;
    assert!(msgs.iter().any(|m| m.images.len() == 1 && m.images[0].id == "att_steer"));
    assert!(msgs.iter().any(|m| {
        m.content == "check this\n\n[Attachments: /files/h.txt (12 B, text/plain)]"
    }));
}

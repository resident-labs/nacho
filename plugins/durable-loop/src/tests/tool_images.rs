use nacho_contracts::agent::LoopPhase;
use nacho_contracts::llm::ImageAttachment;
use serde_json::{Value, json};

use crate::driver;

use super::{FakeHost, block_on, request, response, tool_call};

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";

fn sample_image() -> ImageAttachment {
    ImageAttachment {
        id: "img_1".to_owned(),
        name: "preview.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 68,
        data_base64: PNG_1X1_B64.to_owned(),
    }
}

#[test]
fn tool_images_attach_to_message_and_event_without_base64_in_text_content() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.tool_images
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(sample_image());
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .extend([
            response("", vec![tool_call("call-img", r#"{"code": "1+1"}"#)]),
            response("saw it", Vec::new()),
        ]);

    let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "saw it".to_owned()
        }
    );

    let requests = host
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert_eq!(requests.len(), 2);
    let tool_msg = requests[1]
        .messages
        .iter()
        .find(|msg| msg.role == "tool")
        .expect("tool message");
    assert!(!tool_msg.content.contains(PNG_1X1_B64));
    assert!(!tool_msg.content.contains("\"images\""));
    assert_eq!(tool_msg.images.len(), 1);
    assert_eq!(tool_msg.images[0].mime_type, "image/png");
    assert_eq!(tool_msg.images[0].size_bytes, 68);
    assert_eq!(tool_msg.images[0].data_base64, PNG_1X1_B64);

    let results: Vec<Value> = host
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .filter(|(kind, _)| kind == "tool_result")
        .map(|(_, payload)| payload.clone())
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["result"]["images"][0]["mime_type"], json!("image/png"));
    assert_eq!(results[0]["result"]["images"][0]["size_bytes"], json!(68));
    assert_eq!(results[0]["result"]["images"][0]["data_base64"], json!(PNG_1X1_B64));
}

#[test]
fn non_vision_model_strips_tool_images_via_messages_for_model() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.tool_images
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(sample_image());
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .extend([
            response("", vec![tool_call("call-img", r#"{"code": "1+1"}"#)]),
            response("text only", Vec::new()),
        ]);

    let mut req = request(4, None);
    req.supports_vision = Some(false);
    let turn = block_on(driver::run_turn(&host, req)).unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "text only".to_owned()
        }
    );

    let requests = host
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert_eq!(requests.len(), 2);
    let tool_msg = requests[1]
        .messages
        .iter()
        .find(|msg| msg.role == "tool")
        .expect("tool message");
    assert!(tool_msg.images.is_empty());
    assert!(tool_msg.content.contains("[image omitted]"));
    assert!(!tool_msg.content.contains(PNG_1X1_B64));

    let results: Vec<Value> = host
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .filter(|(kind, _)| kind == "tool_result")
        .map(|(_, payload)| payload.clone())
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["result"]["images"].as_array().map(Vec::len), Some(1));
}

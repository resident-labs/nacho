use std::collections::HashSet;

use nacho_contracts::llm::{ChatMessage, ImageAttachment};

pub enum MessagePart<'a> {
    Text(&'a str),
    Image(&'a ImageAttachment),
}

pub fn parts(message: &ChatMessage) -> Vec<MessagePart<'_>> {
    if message.images.is_empty() {
        return vec![MessagePart::Text(&message.content)];
    }
    let mut mentioned = HashSet::new();
    let inline = parse_inline(&message.content, &message.images, &mut mentioned);
    let mut result = Vec::with_capacity(message.images.len() + inline.len());
    for image in &message.images {
        if !mentioned.contains(image.id.as_str()) {
            result.push(MessagePart::Image(image));
        }
    }
    result.extend(inline);
    if result.is_empty() {
        result.push(MessagePart::Text(&message.content));
    }
    result
}

fn parse_inline<'a>(
    text: &'a str,
    images: &'a [ImageAttachment],
    mentioned: &mut HashSet<&'a str>,
) -> Vec<MessagePart<'a>> {
    let mut out = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(rel_start) = text[cursor..].find("[Image:") else {
            push_text(&mut out, &text[cursor..]);
            break;
        };
        let start = cursor + rel_start;
        let Some(rel_end) = text[start..].find(']') else {
            push_text(&mut out, &text[cursor..]);
            break;
        };
        let end = start + rel_end + 1;
        if let Some(image) = match_mention(&text[start..end], images) {
            push_text(&mut out, &text[cursor..start]);
            mentioned.insert(image.id.as_str());
            out.push(MessagePart::Image(image));
            cursor = end;
        } else {
            push_text(&mut out, &text[cursor..end]);
            cursor = end;
        }
    }
    out
}

fn match_mention<'a>(token: &str, images: &'a [ImageAttachment]) -> Option<&'a ImageAttachment> {
    let inner = token.strip_prefix("[Image:")?.strip_suffix(']')?;
    let ref_pos = inner.rfind("ref=")?;
    let id = inner[ref_pos + 4..].trim();
    images.iter().find(|img| img.id == id)
}

fn push_text<'a>(out: &mut Vec<MessagePart<'a>>, slice: &'a str) {
    if !slice.is_empty() {
        out.push(MessagePart::Text(slice));
    }
}

pub fn normalize_image_mime(mime: &str) -> &str {
    let base = mime.split(';').next().unwrap_or(mime).trim();
    if base.eq_ignore_ascii_case("image/jpg") {
        "image/jpeg"
    } else {
        base
    }
}

pub fn tool_text_omitting_images(message: &ChatMessage) -> String {
    if message.images.is_empty() {
        return message.content.clone();
    }
    let note = if message.images.len() == 1 {
        "[1 tool image omitted: this adapter does not support images in tool results]".to_owned()
    } else {
        format!(
            "[{} tool images omitted: this adapter does not support images in tool results]",
            message.images.len()
        )
    };
    if message.content.trim().is_empty() {
        note
    } else {
        format!("{}\n{note}", message.content)
    }
}

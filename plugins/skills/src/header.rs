use std::io::{BufRead, BufReader, Read};

use serde::Deserialize;

const MAX_HEADER_BYTES: usize = 4096;
const MAX_DESCRIPTION_BYTES: usize = 512;

#[derive(Deserialize)]
struct Header {
    name: String,
    description: String,
}

pub(crate) fn valid_name(name: &str) -> bool {
    name.len() <= 64
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

pub(crate) fn description(source: impl Read, expected_name: &str) -> Option<String> {
    let mut reader = BufReader::new(source.take((MAX_HEADER_BYTES + 1) as u64));
    let mut line = String::new();
    let mut total = reader.read_line(&mut line).ok()?;
    if line.trim_end_matches(['\r', '\n']) != "---" {
        return None;
    }
    let mut yaml = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).ok()?;
        total += bytes;
        if bytes == 0 || total > MAX_HEADER_BYTES {
            return None;
        }
        if line.trim_end_matches(['\r', '\n']) == "---" {
            break;
        }
        yaml.push_str(&line);
    }
    let header: Header = yaml_serde::from_str(&yaml).ok()?;
    let description = header.description.trim();
    if header.name != expected_name
        || description.is_empty()
        || description.len() > MAX_DESCRIPTION_BYTES
        || description
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    Some(description.to_owned())
}

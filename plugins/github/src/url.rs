use crate::host::HostError;

pub(crate) fn validate_repo_segment(label: &str, raw: &str) -> Result<(), HostError> {
    let invalid = raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || matches!(ch, '/' | '\\' | '?' | '#')
        });
    if invalid {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid {label} `{raw}`"),
        ));
    }
    Ok(())
}

pub(crate) fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

pub(crate) fn repo_prefix(owner: &str, repo: &str) -> Result<String, HostError> {
    validate_repo_segment("owner", owner)?;
    validate_repo_segment("repo", repo)?;
    Ok(format!(
        "/repos/{}/{}",
        percent_encode_segment(owner),
        percent_encode_segment(repo),
    ))
}

pub(crate) fn validate_and_encode_file_path(path: &str) -> Result<String, HostError> {
    let trimmed = path.trim_start_matches('/');
    let bad_chars = trimmed.is_empty()
        || trimmed.ends_with('/')
        || trimmed.chars().any(|ch| ch.is_control() || ch == '\\');
    if bad_chars
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid file path `{path}`"),
        ));
    }
    Ok(encode_path_segments(trimmed))
}

pub(crate) fn validate_ref_name(label: &str, raw: &str) -> Result<(), HostError> {
    let bad_chars = raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\');
    if bad_chars
        || raw
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid {label} `{raw}`"),
        ));
    }
    Ok(())
}

pub(crate) fn encode_path_segments(raw: &str) -> String {
    raw.split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn validate_state(state: &str) -> Result<&str, HostError> {
    match state {
        "open" | "closed" | "all" => Ok(state),
        _ => Err(HostError::new(
            "invalid_argument",
            format!("state must be one of `open`, `closed`, or `all`, got `{state}`"),
        )),
    }
}

pub(crate) fn validate_positive_number(number: u64) -> Result<(), HostError> {
    if number == 0 {
        return Err(HostError::new("invalid_argument", "number must be >= 1"));
    }
    Ok(())
}

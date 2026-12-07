use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use base64::Engine as _;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::api::CloudflareConfig;
use crate::compute_proxy;
use crate::stream_exec::{StreamExecError, parse_export_http_error, validate_rel_path};

pub const MAX_ENTRIES: usize = 200;
pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_WIRE_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_SUBJECTS: usize = 64;
pub const MAX_SUBJECT_BYTES: usize = 256;
pub const MAX_TOTAL_SUBJECTS_BYTES: usize = 16 * 1024;

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const ENTRIES_LIMIT_SENTINEL: &str = "nacho_entries_limit_exceeded";
const SUBJECTS_LIMIT_SENTINEL: &str = "nacho_subjects_limit_exceeded";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportChangesReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    pub base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit_sha: Option<String>,
    pub expected_generation: String,
    pub expected_workspace_id: String,
    pub max_entries: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportChangesRes {
    pub generation: String,
    pub workspace_id: String,
    pub base_tree_sha: String,
    pub snapshot_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commit_subjects: Vec<String>,
    pub entries: Vec<ExportChangeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportChangeEntry {
    File {
        path: String,
        mode: String,
        bytes_base64: String,
        size_bytes: usize,
    },
    Delete {
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkPublishedReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub snapshot_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkPublishedRes {
    pub generation: String,
    pub workspace_id: String,
    pub published_tree_sha: String,
}

struct EffectiveCaps {
    max_entries: usize,
    max_file_bytes: usize,
    max_total_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireExportChangeEntry {
    kind: String,
    path: String,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    bytes_base64: Option<String>,
    #[serde(default)]
    size_bytes: Option<usize>,
}

impl WireExportChangeEntry {
    fn into_entry(self) -> Result<ExportChangeEntry, &'static str> {
        match self.kind.as_str() {
            "file" => match (self.mode, self.bytes_base64, self.size_bytes) {
                (Some(mode), Some(bytes_base64), Some(size_bytes)) => Ok(ExportChangeEntry::File {
                    path: self.path,
                    mode,
                    bytes_base64,
                    size_bytes,
                }),
                _ => Err("file entry requires mode, bytes_base64, and size_bytes"),
            },
            "delete" => {
                if self.mode.is_none()
                    && self.bytes_base64.is_none()
                    && self.size_bytes.is_none()
                {
                    Ok(ExportChangeEntry::Delete { path: self.path })
                } else {
                    Err("delete entry must not carry file fields")
                }
            }
            _ => Err("unknown export change entry kind"),
        }
    }
}

struct BoundedEntriesSeed {
    max_len: usize,
}

impl<'de> DeserializeSeed<'de> for BoundedEntriesSeed {
    type Value = Vec<ExportChangeEntry>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(BoundedEntriesVisitor {
            max_len: self.max_len,
        })
    }
}

struct BoundedEntriesVisitor {
    max_len: usize,
}

impl<'de> Visitor<'de> for BoundedEntriesVisitor {
    type Value = Vec<ExportChangeEntry>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "an entries array of at most {} items", self.max_len)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        loop {
            if out.len() == self.max_len {
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom(ENTRIES_LIMIT_SENTINEL));
                }
                break;
            }
            let Some(wire) = seq.next_element::<WireExportChangeEntry>()? else {
                break;
            };
            out.push(wire.into_entry().map_err(de::Error::custom)?);
        }
        Ok(out)
    }
}

struct BoundedVecSeed<T> {
    max_len: usize,
    sentinel: &'static str,
    _marker: PhantomData<T>,
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for BoundedVecSeed<T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(BoundedVecVisitor {
            max_len: self.max_len,
            sentinel: self.sentinel,
            _marker: PhantomData,
        })
    }
}

struct BoundedVecVisitor<T> {
    max_len: usize,
    sentinel: &'static str,
    _marker: PhantomData<T>,
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedVecVisitor<T> {
    type Value = Vec<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a sequence of at most {} items", self.max_len)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        loop {
            if out.len() == self.max_len {
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::custom(self.sentinel));
                }
                break;
            }
            let Some(item) = seq.next_element::<T>()? else {
                break;
            };
            out.push(item);
        }
        Ok(out)
    }
}

fn set_once<T, E: de::Error>(slot: &mut Option<T>, val: T, name: &'static str) -> Result<(), E> {
    if slot.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *slot = Some(val);
    Ok(())
}

struct BoundedExportChangesSeed {
    max_entries: usize,
}

impl<'de> DeserializeSeed<'de> for BoundedExportChangesSeed {
    type Value = ExportChangesRes;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(BoundedExportChangesVisitor {
            max_entries: self.max_entries,
        })
    }
}

struct BoundedExportChangesVisitor {
    max_entries: usize,
}

impl<'de> Visitor<'de> for BoundedExportChangesVisitor {
    type Value = ExportChangesRes;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExportChangesRes JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut generation = None;
        let mut workspace_id = None;
        let mut base_tree_sha = None;
        let mut snapshot_tree_sha = None;
        let mut head_sha: Option<Option<String>> = None;
        let mut commit_subjects: Option<Vec<String>> = None;
        let mut entries = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "generation" => set_once(&mut generation, map.next_value()?, "generation")?,
                "workspace_id" => set_once(&mut workspace_id, map.next_value()?, "workspace_id")?,
                "base_tree_sha" => {
                    set_once(&mut base_tree_sha, map.next_value()?, "base_tree_sha")?;
                }
                "snapshot_tree_sha" => {
                    set_once(
                        &mut snapshot_tree_sha,
                        map.next_value()?,
                        "snapshot_tree_sha",
                    )?;
                }
                "head_sha" => set_once(&mut head_sha, map.next_value()?, "head_sha")?,
                "commit_subjects" => {
                    let val = map.next_value_seed(BoundedVecSeed::<String> {
                        max_len: MAX_SUBJECTS,
                        sentinel: SUBJECTS_LIMIT_SENTINEL,
                        _marker: PhantomData,
                    })?;
                    set_once(&mut commit_subjects, val, "commit_subjects")?;
                }
                "entries" => {
                    let val = map.next_value_seed(BoundedEntriesSeed {
                        max_len: self.max_entries,
                    })?;
                    set_once(&mut entries, val, "entries")?;
                }
                _ => {
                    let _ = map.next_value::<de::IgnoredAny>()?;
                }
            }
        }
        Ok(ExportChangesRes {
            generation: generation.ok_or_else(|| de::Error::missing_field("generation"))?,
            workspace_id: workspace_id.ok_or_else(|| de::Error::missing_field("workspace_id"))?,
            base_tree_sha: base_tree_sha
                .ok_or_else(|| de::Error::missing_field("base_tree_sha"))?,
            snapshot_tree_sha: snapshot_tree_sha
                .ok_or_else(|| de::Error::missing_field("snapshot_tree_sha"))?,
            head_sha: head_sha.flatten(),
            commit_subjects: commit_subjects.unwrap_or_default(),
            entries: entries.ok_or_else(|| de::Error::missing_field("entries"))?,
        })
    }
}

pub(crate) fn validate_session_segment(session_id: &str) -> Result<(), StreamExecError> {
    if session_id.is_empty()
        || matches!(session_id, "." | "..")
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(StreamExecError::new(
            "invalid_session_id",
            "session_id must be a single ASCII unreserved path segment",
        ));
    }
    Ok(())
}

pub(crate) fn validate_oid(raw: &str, field: &str) -> Result<String, StreamExecError> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StreamExecError::new(
            "invalid_input",
            format!("{field} must be a 40-character hexadecimal Git OID"),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

pub(crate) fn is_lower_hex_oid(raw: &str) -> bool {
    raw.len() == 40
        && raw
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn validate_identity<'a>(
    expected_gen: &'a str,
    expected_ws: &'a str,
) -> Result<(&'a str, &'a str), StreamExecError> {
    if expected_gen.is_empty()
        || expected_gen.trim() != expected_gen
        || expected_ws.is_empty()
        || expected_ws.trim() != expected_ws
    {
        return Err(StreamExecError::new(
            "invalid_input",
            "expected_generation and expected_workspace_id must be non-empty exact strings",
        ));
    }
    Ok((expected_gen, expected_ws))
}

fn validate_entry_path(path: &str) -> Result<(), StreamExecError> {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg == ".git")
    {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "exported entry path is invalid",
        ));
    }
    Ok(())
}

pub(crate) async fn export_changes_direct(
    config: &CloudflareConfig,
    req: &ExportChangesReq,
) -> Result<ExportChangesRes, StreamExecError> {
    validate_session_segment(&req.session_id)?;
    let (expected_gen, expected_ws) =
        validate_identity(&req.expected_generation, &req.expected_workspace_id)?;
    let base_tree_sha = validate_oid(&req.base_tree_sha, "base_tree_sha")?;
    let base_commit_sha = match req
        .base_commit_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sha) => Some(validate_oid(sha, "base_commit_sha")?),
        None => None,
    };
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        validate_rel_path(subpath)?;
    }
    let caps = EffectiveCaps {
        max_entries: req.max_entries.min(MAX_ENTRIES),
        max_file_bytes: req.max_file_bytes.min(MAX_FILE_BYTES),
        max_total_bytes: req.max_total_bytes.min(MAX_TOTAL_BYTES),
    };
    let body = build_export_body(
        req,
        &base_tree_sha,
        base_commit_sha.as_deref(),
        (expected_gen, expected_ws),
        &caps,
    );
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "changes/export");
    let raw = post_json_streaming(config, &url, body, MAX_WIRE_RESPONSE_BYTES).await?;
    let parsed = parse_export_changes_bounded(&raw, caps.max_entries)?;
    validate_export_changes_response(&parsed, expected_gen, expected_ws, &base_tree_sha, &caps)?;
    Ok(parsed)
}

fn parse_export_changes_bounded(
    raw: &[u8],
    max_entries: usize,
) -> Result<ExportChangesRes, StreamExecError> {
    let mut de = serde_json::Deserializer::from_slice(raw);
    let res = BoundedExportChangesSeed { max_entries }
        .deserialize(&mut de)
        .map_err(map_bounded_decode_error)?;
    de.end()
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    Ok(res)
}

fn map_bounded_decode_error(err: serde_json::Error) -> StreamExecError {
    let msg = err.to_string();
    if msg.contains(ENTRIES_LIMIT_SENTINEL) {
        StreamExecError::new(
            "payload_too_large",
            "exported entry count exceeds max_entries limit",
        )
    } else if msg.contains(SUBJECTS_LIMIT_SENTINEL) {
        StreamExecError::new("cloudflare_decode", "commit_subjects count exceeds maximum")
    } else {
        StreamExecError::new("cloudflare_decode", msg)
    }
}

fn build_export_body(
    req: &ExportChangesReq,
    base_tree_sha: &str,
    base_commit_sha: Option<&str>,
    identity: (&str, &str),
    caps: &EffectiveCaps,
) -> Value {
    let mut map = Map::new();
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        map.insert("repo_subpath".to_owned(), Value::String(subpath.to_owned()));
    }
    map.insert(
        "base_tree_sha".to_owned(),
        Value::String(base_tree_sha.to_owned()),
    );
    if let Some(commit) = base_commit_sha {
        map.insert(
            "base_commit_sha".to_owned(),
            Value::String(commit.to_owned()),
        );
    }
    map.insert(
        "expected_generation".to_owned(),
        Value::String(identity.0.to_owned()),
    );
    map.insert(
        "expected_workspace_id".to_owned(),
        Value::String(identity.1.to_owned()),
    );
    map.insert("max_entries".to_owned(), Value::from(caps.max_entries));
    map.insert(
        "max_file_bytes".to_owned(),
        Value::from(caps.max_file_bytes),
    );
    map.insert(
        "max_total_bytes".to_owned(),
        Value::from(caps.max_total_bytes),
    );
    Value::Object(map)
}

pub(crate) async fn mark_published_direct(
    config: &CloudflareConfig,
    req: &MarkPublishedReq,
) -> Result<MarkPublishedRes, StreamExecError> {
    validate_session_segment(&req.session_id)?;
    let (expected_gen, expected_ws) =
        validate_identity(&req.expected_generation, &req.expected_workspace_id)?;
    let snapshot_tree_sha = validate_oid(&req.snapshot_tree_sha, "snapshot_tree_sha")?;
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        validate_rel_path(subpath)?;
    }
    if let Some(branch) = req.branch.as_deref() {
        validate_branch_ref(branch)?;
    }
    let mut map = Map::new();
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        map.insert("repo_subpath".to_owned(), Value::String(subpath.to_owned()));
    }
    if let Some(branch) = req.branch.as_deref() {
        map.insert("branch".to_owned(), Value::String(branch.to_owned()));
    }
    map.insert(
        "snapshot_tree_sha".to_owned(),
        Value::String(snapshot_tree_sha.clone()),
    );
    map.insert(
        "expected_generation".to_owned(),
        Value::String(expected_gen.to_owned()),
    );
    map.insert(
        "expected_workspace_id".to_owned(),
        Value::String(expected_ws.to_owned()),
    );
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "changes/published");
    let raw = post_json_streaming(config, &url, Value::Object(map), MAX_ERROR_RESPONSE_BYTES).await?;
    let parsed: MarkPublishedRes = serde_json::from_slice(&raw)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    validate_mark_published_response(&parsed, expected_gen, expected_ws, &snapshot_tree_sha)?;
    Ok(parsed)
}

async fn post_json_streaming(
    config: &CloudflareConfig,
    url: &str,
    body: Value,
    max_ok_bytes: usize,
) -> Result<Vec<u8>, StreamExecError> {
    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|err| StreamExecError::new("cloudflare_http", err.to_string()))?;
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(token) = config.api_token.as_deref().filter(|t| !t.trim().is_empty()) {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .map_err(|err| StreamExecError::new("cloudflare_http", err.to_string()))?;
    let status = resp.status().as_u16();
    if status >= 400 {
        let err_bytes = read_error_bounded(resp, MAX_ERROR_RESPONSE_BYTES).await;
        let err_text = String::from_utf8_lossy(&err_bytes);
        return Err(parse_export_http_error(url, status, &err_text));
    }
    read_response_bounded(resp, max_ok_bytes).await
}

pub(crate) async fn read_response_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, StreamExecError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(StreamExecError::new(
            "payload_too_large",
            "response content-length exceeds maximum wire limit",
        ));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| StreamExecError::new("cloudflare_http", err.to_string()))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(StreamExecError::new(
                "payload_too_large",
                "response body exceeds maximum wire limit",
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(crate) async fn read_error_bounded(mut resp: reqwest::Response, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        out.extend_from_slice(&chunk[..take]);
        if out.len() >= max_bytes {
            break;
        }
    }
    out
}

fn validate_export_changes_response(
    parsed: &ExportChangesRes,
    expected_gen: &str,
    expected_ws: &str,
    base_tree_sha: &str,
    caps: &EffectiveCaps,
) -> Result<(), StreamExecError> {
    if parsed.generation != expected_gen {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "changeset generation does not match expected generation",
        ));
    }
    if parsed.workspace_id != expected_ws {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "changeset workspace_id does not match expected workspace_id",
        ));
    }
    if parsed.base_tree_sha != base_tree_sha {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "response base_tree_sha does not match requested base_tree_sha",
        ));
    }
    if !is_lower_hex_oid(&parsed.snapshot_tree_sha) {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "response snapshot_tree_sha must be a 40-character lowercase hex OID",
        ));
    }
    if let Some(ref head) = parsed.head_sha
        && !is_lower_hex_oid(head)
    {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "response head_sha must be a 40-character lowercase hex OID",
        ));
    }
    if parsed.entries.is_empty() != (parsed.snapshot_tree_sha == parsed.base_tree_sha) {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "entries emptiness must match snapshot_tree_sha == base_tree_sha",
        ));
    }
    validate_subjects(&parsed.commit_subjects)?;
    validate_entries(&parsed.entries, caps)
}

fn validate_subjects(subjects: &[String]) -> Result<(), StreamExecError> {
    if subjects.len() > MAX_SUBJECTS {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "commit_subjects count exceeds maximum",
        ));
    }
    let mut total = 0_usize;
    for subject in subjects {
        if subject.len() > MAX_SUBJECT_BYTES {
            return Err(StreamExecError::new(
                "cloudflare_decode",
                "commit subject exceeds maximum byte length",
            ));
        }
        total = total
            .checked_add(subject.len())
            .filter(|&sum| sum <= MAX_TOTAL_SUBJECTS_BYTES)
            .ok_or_else(|| {
                StreamExecError::new(
                    "cloudflare_decode",
                    "total commit_subjects bytes exceed maximum",
                )
            })?;
    }
    Ok(())
}

fn validate_entries(
    entries: &[ExportChangeEntry],
    caps: &EffectiveCaps,
) -> Result<(), StreamExecError> {
    if entries.len() > caps.max_entries {
        return Err(StreamExecError::new(
            "payload_too_large",
            "exported entry count exceeds max_entries limit",
        ));
    }
    let mut prev_path: Option<&str> = None;
    let mut total_bytes = 0_usize;
    for entry in entries {
        let path = match entry {
            ExportChangeEntry::Delete { path } => path.as_str(),
            ExportChangeEntry::File { path, .. } => path.as_str(),
        };
        validate_entry_path(path)?;
        if let Some(prev) = prev_path
            && path <= prev
        {
            return Err(StreamExecError::new(
                "cloudflare_decode",
                "exported entry paths must be strictly sorted and unique",
            ));
        }
        prev_path = Some(path);
        if let ExportChangeEntry::File {
            mode,
            bytes_base64,
            size_bytes,
            ..
        } = entry
        {
            validate_file_entry(mode, bytes_base64, *size_bytes, caps, &mut total_bytes)?;
        }
    }
    Ok(())
}

fn validate_file_entry(
    mode: &str,
    bytes_base64: &str,
    size_bytes: usize,
    caps: &EffectiveCaps,
    total_bytes: &mut usize,
) -> Result<(), StreamExecError> {
    if !matches!(mode, "100644" | "100755" | "120000") {
        return Err(StreamExecError::new(
            "unsupported_entry_type",
            format!("unsupported exported file mode: {mode}"),
        ));
    }
    if size_bytes > caps.max_file_bytes {
        return Err(StreamExecError::new(
            "payload_too_large",
            "exported file exceeds max_file_bytes limit",
        ));
    }
    let max_b64_len = caps.max_file_bytes.div_ceil(3).saturating_mul(4);
    if bytes_base64.len() > max_b64_len {
        return Err(StreamExecError::new(
            "payload_too_large",
            "encoded file exceeds max_file_bytes limit",
        ));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(bytes_base64)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    if decoded.len() != size_bytes {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "reported size_bytes does not match decoded byte length",
        ));
    }
    *total_bytes = total_bytes
        .checked_add(size_bytes)
        .filter(|&sum| sum <= caps.max_total_bytes)
        .ok_or_else(|| {
            StreamExecError::new(
                "payload_too_large",
                "exported changeset exceeds max_total_bytes limit",
            )
        })?;
    Ok(())
}

fn validate_branch_ref(branch: &str) -> Result<(), StreamExecError> {
    let invalid = branch.is_empty()
        || branch == "@"
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
        || branch.split('/').any(|seg| {
            seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') || seg.ends_with(".lock")
        });
    if invalid {
        return Err(StreamExecError::new(
            "invalid_branch",
            format!("invalid branch `{branch}`"),
        ));
    }
    Ok(())
}

fn validate_mark_published_response(
    parsed: &MarkPublishedRes,
    expected_gen: &str,
    expected_ws: &str,
    snapshot_tree_sha: &str,
) -> Result<(), StreamExecError> {
    if parsed.generation != expected_gen {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "published response generation does not match expected generation",
        ));
    }
    if parsed.workspace_id != expected_ws {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "published response workspace_id does not match expected workspace_id",
        ));
    }
    if parsed.published_tree_sha != snapshot_tree_sha {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "published_tree_sha does not match requested snapshot_tree_sha",
        ));
    }
    Ok(())
}

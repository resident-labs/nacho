use std::collections::BTreeMap;

use nacho_contracts::exec::{ExecBackendHint, ExecResult};
use nacho_contracts::projects::SearchHit;
use nacho_contracts::tools::InvokeToolRes;
use nacho_kernel::KernelError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub const READ_FILE: &str = "read_file";
pub const WRITE_FILE: &str = "write_file";
pub const EDIT_FILE: &str = "edit_file";
pub const LIST_FILES: &str = "list_files";
pub const SEARCH_FILES: &str = "search_files";
pub const RUN_COMMAND: &str = "run_command";
pub const CODE_EXEC: &str = "code_exec";

#[derive(Debug, Deserialize)]
pub struct ReadArgs {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<u32>,
    #[serde(default)]
    pub end_line: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct WriteArgs {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct EditArgs {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListArgs {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SearchArgs {
    pub query: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RunArgs {
    pub command: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub backend: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CodeArgs {
    #[serde(alias = "command")]
    pub code: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub backend: Option<String>,
}

pub fn decode_args<T: DeserializeOwned>(arguments: &Value) -> Result<T, KernelError> {
    serde_json::from_value(arguments.clone())
        .map_err(|err| KernelError::plugin("invalid_arguments", format!("invalid tool arguments: {err}")))
}

pub fn parse_backend(value: Option<&str>) -> ExecBackendHint {
    match value {
        Some("isolate") => ExecBackendHint::Isolate,
        Some("container") => ExecBackendHint::Container,
        Some("local_wasm") => ExecBackendHint::LocalWasm,
        _ => ExecBackendHint::Auto,
    }
}

pub fn is_shell_lang(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "shell" | "sh" | "bash" | "zsh"
    )
}

pub fn is_js_lang(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "" | "js" | "javascript" | "ts" | "typescript" | "nacho-script"
    )
}

pub fn normalize_prefix(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./").trim_start_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.trim_end_matches('/').to_owned()
    }
}

pub fn slice_lines(content: &str, start: Option<u32>, end: Option<u32>) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;
    let first = start.unwrap_or(1).max(1);
    let last = end.unwrap_or(total).min(total);
    if first > total || last < first {
        return String::new();
    }
    lines
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            let number = *index as u32 + 1;
            number >= first && number <= last
        })
        .map(|(_, line)| *line)
        .collect::<Vec<&str>>()
        .join("\n")
}

pub fn diff_counts(old_text: &str, new_text: &str) -> (u32, u32) {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    if old_lines.len() > 1200 || new_lines.len() > 1200 {
        return (new_lines.len() as u32, old_lines.len() as u32);
    }
    let mut table = vec![vec![0u32; new_lines.len() + 1]; old_lines.len() + 1];
    for (old_index, old_line) in old_lines.iter().enumerate() {
        for (new_index, new_line) in new_lines.iter().enumerate() {
            table[old_index + 1][new_index + 1] = if old_line == new_line {
                table[old_index][new_index] + 1
            } else {
                table[old_index][new_index + 1].max(table[old_index + 1][new_index])
            };
        }
    }
    let common = table[old_lines.len()][new_lines.len()];
    (
        new_lines.len() as u32 - common,
        old_lines.len() as u32 - common,
    )
}

pub fn apply_edit(content: &str, old_text: &str, new_text: &str) -> Result<String, KernelError> {
    if !content.contains(old_text) {
        return Err(KernelError::plugin(
            "old_text_not_found",
            "old_text was not found in the file",
        ));
    }
    Ok(content.replacen(old_text, new_text, 1))
}

pub fn scan_snapshot(files: &BTreeMap<String, String>, query: &str, prefix: &str) -> Vec<SearchHit> {
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    for (path, content) in files {
        if !prefix.is_empty() && !path.starts_with(prefix) {
            continue;
        }
        for (index, line) in content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                hits.push(SearchHit {
                    path: path.clone(),
                    line_no: index as u32 + 1,
                    line: line.to_owned(),
                });
            }
            if hits.len() >= 200 {
                return hits;
            }
        }
    }
    hits
}

pub fn read_result(path: &str, content: String, total_lines: u32) -> InvokeToolRes {
    let lines = content.lines().count();
    InvokeToolRes {
        ok: true,
        summary: format!("Read {lines} of {total_lines} lines from {path}"),
        output: content,
        file_path: Some(path.to_owned()),
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

pub fn write_result(path: &str, bytes: usize, additions: u32, deletions: u32) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: format!("Wrote {bytes} bytes to {path}"),
        output: String::new(),
        file_path: Some(path.to_owned()),
        additions,
        deletions,
        backend_used: None,
        exit_code: None,
    }
}

pub fn edit_result(path: &str, additions: u32, deletions: u32) -> InvokeToolRes {
    InvokeToolRes {
        ok: true,
        summary: format!("Edited {path} (+{additions} -{deletions})"),
        output: format!("additions: {additions}, deletions: {deletions}"),
        file_path: Some(path.to_owned()),
        additions,
        deletions,
        backend_used: None,
        exit_code: None,
    }
}

pub fn search_result(query: &str, hits: &[SearchHit]) -> InvokeToolRes {
    let output = hits
        .iter()
        .map(|hit| format!("{}:{}: {}", hit.path, hit.line_no, hit.line))
        .collect::<Vec<String>>()
        .join("\n");
    InvokeToolRes {
        ok: true,
        summary: format!("Found {} matches for {query}", hits.len()),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

pub fn exec_tool_result(
    res: &ExecResult,
    description: Option<&str>,
    label: &str,
) -> InvokeToolRes {
    let summary = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || format!("{label} exited with code {}", res.exit_code),
            str::to_owned,
        );
    InvokeToolRes {
        ok: res.exit_code == 0,
        summary,
        output: combine_output(&res.stdout, &res.stderr),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: (!res.backend_used.is_empty()).then(|| res.backend_used.clone()),
        exit_code: Some(res.exit_code),
    }
}

pub fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (_, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

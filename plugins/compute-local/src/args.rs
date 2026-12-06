use nacho_contracts::exec::ExecBackendHint;
use serde::Deserialize;

pub(crate) const READ_FILE: &str = "read_file";
pub(crate) const WRITE_FILE: &str = "write_file";
pub(crate) const EDIT_FILE: &str = "edit_file";
pub(crate) const LIST_FILES: &str = "list_files";
pub(crate) const SEARCH_FILES: &str = "search_files";
pub(crate) const RUN_COMMAND: &str = "run_command";
pub(crate) const CODE_EXEC: &str = "code_exec";

#[derive(Debug, Deserialize)]
pub(crate) struct ReadArgs {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<u32>,
    #[serde(default)]
    pub end_line: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WriteArgs {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EditArgs {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct ListArgs {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SearchArgs {
    pub query: String,
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RunArgs {
    pub command: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CodeArgs {
    #[serde(alias = "command")]
    pub code: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
}

pub(crate) fn normalized_cwd(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

pub(crate) fn parse_backend(value: Option<&str>) -> ExecBackendHint {
    match value
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("isolate") => ExecBackendHint::Isolate,
        Some("container") => ExecBackendHint::Container,
        Some("local_wasm") => ExecBackendHint::LocalWasm,
        _ => ExecBackendHint::Auto,
    }
}

pub(crate) fn slice_lines(content: &str, start: Option<u32>, end: Option<u32>) -> String {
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

pub(crate) fn diff_counts(old_text: &str, new_text: &str) -> (u32, u32) {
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

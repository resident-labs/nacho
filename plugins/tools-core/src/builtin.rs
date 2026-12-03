use nacho_contracts::exec::ExecBackendHint;
use nacho_contracts::llm::ToolDef;
use serde::Deserialize;
use serde_json::json;

pub(crate) const READ_FILE: &str = "read_file";
pub(crate) const WRITE_FILE: &str = "write_file";
pub(crate) const EDIT_FILE: &str = "edit_file";
pub(crate) const LIST_FILES: &str = "list_files";
pub(crate) const SEARCH_FILES: &str = "search_files";
pub(crate) const RUN_COMMAND: &str = "run_command";
pub(crate) const CODE_EXEC: &str = "code_exec";

pub(crate) fn is_workspace_builtin(name: &str) -> bool {
    matches!(
        name,
        READ_FILE | WRITE_FILE | EDIT_FILE | LIST_FILES | SEARCH_FILES | RUN_COMMAND | CODE_EXEC
    )
}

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
    pub backend: Option<String>,
}

pub(crate) fn definitions() -> Vec<ToolDef> {
    vec![
        read_definition(),
        write_definition(),
        edit_definition(),
        list_definition(),
        search_definition(),
        run_definition(),
        code_definition(),
    ]
}

fn read_definition() -> ToolDef {
    ToolDef {
        name: READ_FILE.to_owned(),
        description: "Read a text file from the active project or session workspace.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path relative to the project root" },
                "start_line": { "type": "integer", "description": "First line to return" },
                "end_line": { "type": "integer", "description": "Last line to return" }
            },
            "required": ["path"]
        }),
    }
}

fn write_definition() -> ToolDef {
    ToolDef {
        name: WRITE_FILE.to_owned(),
        description: "Create or overwrite a file with the given content.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        }),
    }
}

fn edit_definition() -> ToolDef {
    ToolDef {
        name: EDIT_FILE.to_owned(),
        description: "Replace an exact snippet in a file without rewriting the whole file."
            .to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string" },
                "new_text": { "type": "string" }
            },
            "required": ["path", "old_text", "new_text"]
        }),
    }
}

fn list_definition() -> ToolDef {
    ToolDef {
        name: LIST_FILES.to_owned(),
        description: "List files and directories under the active project or workspace.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Optional subdirectory" }
            }
        }),
    }
}

fn search_definition() -> ToolDef {
    ToolDef {
        name: SEARCH_FILES.to_owned(),
        description: "Search file contents for a text query.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "path": { "type": "string", "description": "Optional subdirectory" }
            },
            "required": ["query"]
        }),
    }
}

fn run_definition() -> ToolDef {
    ToolDef {
        name: RUN_COMMAND.to_owned(),
        description: "Run a shell command in the project or cloud workspace and return its output. On cloud runtimes, fast POSIX commands run instantly in the lightweight isolate while heavy builds/compilers (cargo, npm, pytest, git, etc.) escalate automatically or when backend is set to \"container\". Always provide a concise human-readable description.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "description": { "type": "string", "description": "Short 3-7 word description of what this command does" },
                "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds (up to 600000 for builds)" },
                "backend": {
                    "type": "string",
                    "enum": ["auto", "isolate", "container"],
                    "description": "Execution tier on cloud runtimes: auto (isolate-first with container escalation), isolate (fast zero-container POSIX), or container (full Linux build environment)"
                }
            },
            "required": ["command", "description"]
        }),
    }
}

fn code_definition() -> ToolDef {
    ToolDef {
        name: CODE_EXEC.to_owned(),
        description: "Execute JavaScript (language: \"js\", with globals fs = { read(path), write(path, text), remove(path), exists(path), list(prefix?) }, files[path] map, console, and internet fetch()) or shell commands (language: \"sh\") against the session workspace. Always provide a concise human-readable description."
            .to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "Code or shell script to run" },
                "description": { "type": "string", "description": "Short 3-7 word description of what this execution does" },
                "language": { "type": "string", "description": "Use \"js\" for JavaScript isolate or \"sh\" for shell" },
                "timeout_ms": { "type": "integer", "description": "Optional timeout in milliseconds (up to 600000 for builds)" },
                "backend": {
                    "type": "string",
                    "enum": ["auto", "isolate", "container", "local_wasm"]
                }
            },
            "required": ["code", "description"]
        }),
    }
}

pub(crate) fn parse_backend(value: Option<&str>) -> ExecBackendHint {
    match value {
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

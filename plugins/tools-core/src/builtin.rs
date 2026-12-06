use nacho_contracts::compute::ComputeCapability;
use nacho_contracts::llm::ToolDef;
use serde_json::{Value, json};

pub(crate) const READ_FILE: &str = "read_file";
pub(crate) const WRITE_FILE: &str = "write_file";
pub(crate) const EDIT_FILE: &str = "edit_file";
pub(crate) const LIST_FILES: &str = "list_files";
pub(crate) const SEARCH_FILES: &str = "search_files";
pub(crate) const RUN_COMMAND: &str = "run_command";
pub(crate) const CODE_EXEC: &str = "code_exec";

pub(crate) fn is_builtin(name: &str) -> bool {
    required_capability(name).is_some()
}

pub(crate) fn required_capability(name: &str) -> Option<ComputeCapability> {
    match name {
        READ_FILE | WRITE_FILE | EDIT_FILE | LIST_FILES | SEARCH_FILES => {
            Some(ComputeCapability::WorkspaceFiles)
        }
        RUN_COMMAND => Some(ComputeCapability::Shell),
        CODE_EXEC => Some(ComputeCapability::CodeExec),
        _ => None,
    }
}

fn is_js_code_exec(arguments: &Value) -> bool {
    let lang = arguments
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        lang.as_str(),
        "" | "js" | "javascript" | "ts" | "typescript" | "nacho-script"
    )
}

pub(crate) fn required_capabilities_for_invoke(
    name: &str,
    arguments: &Value,
) -> Vec<ComputeCapability> {
    if name == CODE_EXEC {
        return if is_js_code_exec(arguments) {
            vec![ComputeCapability::CodeExec, ComputeCapability::CodeExecJs]
        } else {
            vec![ComputeCapability::CodeExec]
        };
    }
    required_capability(name).into_iter().collect()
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
        description: "Execute JavaScript (language: \"js\", with globals fs, files, console, and internet fetch()) or shell commands (language: \"sh\") against the session workspace. Always provide a concise human-readable description."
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

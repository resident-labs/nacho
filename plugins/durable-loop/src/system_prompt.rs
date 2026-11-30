use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::topics;

use crate::host::{Host, encode};

pub(crate) fn base_prompt(tools: &[ToolDef]) -> String {
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let has_shell = names.contains(&"run_command");
    let verify = if has_shell {
        "and use run_command to verify your work."
    } else {
        "and use code_exec when you need to run code."
    };
    let tool_list = if names.is_empty() {
        "read_file, write_file, edit_file, list_files, search_files, code_exec".to_owned()
    } else {
        names.join(", ")
    };
    format!(
        "You are Nacho, an autonomous coding agent. Inspect the project before changing it, \
         prefer edit_file for surgical changes, {verify} Available tools: {tool_list}. \
         On remote runtimes, fast file and POSIX shell commands run instantly in a lightweight \
         isolate; compilers, test suites, and native toolchains (cargo, npm, pytest, git) \
         escalate automatically to an on-demand Linux container (or pass backend: \"container\" \
         with an optional timeout_ms)."
    )
}

pub(crate) async fn build<H: Host>(host: &H, session_id: &str, tools: &[ToolDef]) -> String {
    let base = base_prompt(tools);
    let payload = SystemPromptPayload {
        session_id: session_id.to_owned(),
        sections: Vec::new(),
    };
    let Ok(encoded) = encode(&payload) else {
        return base;
    };
    let Ok(Some(value)) = host
        .emit_intercept(topics::AGENT_SYSTEM_PROMPT, encoded)
        .await
    else {
        return base;
    };
    let Ok(response) = serde_json::from_value::<SystemPromptPayload>(value) else {
        return base;
    };
    join_sections(base, response.sections)
}

fn join_sections(base: String, sections: Vec<SystemPromptSection>) -> String {
    let mut parts = vec![base];
    for section in sections {
        let trimmed = section.text.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    parts.join("\n")
}

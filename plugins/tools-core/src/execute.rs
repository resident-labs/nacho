use std::collections::BTreeMap;

use nacho_contracts::exec::CodeModeRunReq;
use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::projects::{
    GetSessionProjectReq, LocalFileEntry, LocalFsEditReq, LocalFsListReq, LocalFsListRes,
    LocalFsReadReq, LocalFsReadRes, LocalFsSearchReq, LocalFsSearchRes, LocalFsWriteReq,
    ProjectInfo, SearchHit, SessionProjectRes, ShellRunReq, ShellRunRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{
    ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotReq, SnapshotRes, WriteFileReq,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::builtin::{
    CODE_EXEC, CodeArgs, EDIT_FILE, EditArgs, LIST_FILES, ListArgs, READ_FILE, RUN_COMMAND,
    ReadArgs, RunArgs, SEARCH_FILES, SearchArgs, WRITE_FILE, WriteArgs, diff_counts, parse_backend,
    slice_lines,
};
use crate::host::{Host, HostError, call_json, call_void, decode};
use crate::sandbox;
use crate::store;

pub(crate) async fn dispatch_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let mode = store::session_tool_mode(host, &request.session_id).await;
    if !mode.allows_tool(&request.tool_name) {
        return Err(HostError::new(
            "tool_disabled",
            format!(
                "tool '{}' is disabled in {} tool mode",
                request.tool_name,
                mode.as_str()
            ),
        ));
    }
    if !request.host_only
        && sandbox::session_sandbox(host, &request.session_id)
            .await?
            .is_some()
    {
        return dispatch_sandbox_tool(host, request).await;
    }
    dispatch_local_tool(host, request).await
}

async fn dispatch_sandbox_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    if !crate::builtin::is_workspace_builtin(&request.tool_name)
        && store::list_tools(host)
            .await
            .iter()
            .any(|tool| tool.def.name == request.tool_name)
    {
        return external_tool(host, request).await;
    }
    sandbox::invoke_tool(host, request).await
}

async fn dispatch_local_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    if store::disabled_builtins(host)
        .await
        .contains(&request.tool_name)
        && store::list_tools(host)
            .await
            .iter()
            .any(|tool| tool.def.name == request.tool_name)
    {
        return external_tool(host, request).await;
    }
    match request.tool_name.as_str() {
        READ_FILE => read_file_tool(host, request).await,
        WRITE_FILE => write_file_tool(host, request).await,
        EDIT_FILE => edit_file_tool(host, request).await,
        LIST_FILES => list_files_tool(host, request).await,
        SEARCH_FILES => search_files_tool(host, request).await,
        RUN_COMMAND => run_command_tool(host, request).await,
        CODE_EXEC => code_exec_tool(host, request).await,
        _ => external_tool(host, request).await,
    }
}

fn decode_args<T: DeserializeOwned>(arguments: &Value) -> Result<T, HostError> {
    decode(arguments.clone()).map_err(|error| {
        HostError::new(
            "invalid_arguments",
            format!("invalid tool arguments: {}", error.message),
        )
    })
}

async fn project_info<H: Host>(host: &H, session_id: &str) -> Option<ProjectInfo> {
    let request = GetSessionProjectReq {
        session_id: session_id.to_owned(),
    };
    let response: SessionProjectRes =
        call_json(host, services::PROJECTS, "get_session_project", &request)
            .await
            .ok()?;
    response.project
}

fn service_unavailable(error: &HostError, service: &str) -> bool {
    error.code == "unknown_service"
        || error.code == "service_not_found"
        || (error.message.contains("not found") && error.message.contains(service))
}

async fn read_file_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: ReadArgs = decode_args(&request.arguments)?;
    if let Some(project) = project_info(host, &request.session_id).await {
        let local = LocalFsReadReq {
            root: project.root_path,
            path: args.path.clone(),
            start_line: args.start_line,
            end_line: args.end_line,
            full: false,
        };
        match call_json::<_, _, LocalFsReadRes>(host, services::FS_LOCAL, "read", &local).await {
            Ok(response) => return Ok(read_result(&args.path, response)),
            Err(error) if service_unavailable(&error, services::FS_LOCAL) => {}
            Err(error) => return Err(error),
        }
    }
    let workspace = ReadFileReq {
        session_id: request.session_id.clone(),
        path: args.path.clone(),
    };
    let response: ReadFileRes =
        call_json(host, services::WORKSPACE, "read_file", &workspace).await?;
    let Some(content) = response.content else {
        return Err(not_found(&args.path));
    };
    let total_lines = content.lines().count() as u32;
    let sliced = slice_lines(&content, args.start_line, args.end_line);
    Ok(read_result(
        &args.path,
        LocalFsReadRes {
            content: sliced,
            total_lines,
        },
    ))
}

fn read_result(path: &str, response: LocalFsReadRes) -> InvokeToolRes {
    let lines = response.content.lines().count();
    InvokeToolRes {
        ok: true,
        summary: format!("Read {lines} of {} lines from {path}", response.total_lines),
        output: response.content,
        file_path: Some(path.to_owned()),
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

async fn write_file_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: WriteArgs = decode_args(&request.arguments)?;
    if let Some(project) = project_info(host, &request.session_id).await {
        let previous = read_local_optional(host, &project.root_path, &args.path).await;
        let (additions, deletions) = diff_counts(&previous, &args.content);
        let local = LocalFsWriteReq {
            root: project.root_path,
            path: args.path.clone(),
            content: args.content.clone(),
        };
        match call_json::<_, _, Value>(host, services::FS_LOCAL, "write", &local).await {
            Ok(_) => {
                return Ok(write_result(
                    &args.path,
                    args.content.len(),
                    additions,
                    deletions,
                ));
            }
            Err(error) if service_unavailable(&error, services::FS_LOCAL) => {}
            Err(error) => return Err(error),
        }
    }
    let previous = read_workspace(host, &request.session_id, &args.path)
        .await
        .unwrap_or_default();
    let (additions, deletions) = diff_counts(&previous, &args.content);
    let workspace = WriteFileReq {
        session_id: request.session_id.clone(),
        path: args.path.clone(),
        content: args.content.clone(),
    };
    call_void(host, services::WORKSPACE, "write_file", &workspace).await?;
    Ok(write_result(
        &args.path,
        args.content.len(),
        additions,
        deletions,
    ))
}

async fn read_local_optional<H: Host>(host: &H, root: &str, path: &str) -> String {
    let local = LocalFsReadReq {
        root: root.to_owned(),
        path: path.to_owned(),
        start_line: None,
        end_line: None,
        full: false,
    };
    call_json::<_, _, LocalFsReadRes>(host, services::FS_LOCAL, "read", &local)
        .await
        .map_or_else(|_| String::new(), |res| res.content)
}

fn write_result(path: &str, bytes: usize, additions: u32, deletions: u32) -> InvokeToolRes {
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

async fn edit_file_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: EditArgs = decode_args(&request.arguments)?;
    if args.old_text.is_empty() {
        return Err(HostError::new(
            "invalid_arguments",
            "old_text must not be empty",
        ));
    }
    let (additions, deletions) = diff_counts(&args.old_text, &args.new_text);
    if let Some(project) = project_info(host, &request.session_id).await {
        let local = LocalFsEditReq {
            root: project.root_path,
            path: args.path.clone(),
            old_text: args.old_text.clone(),
            new_text: args.new_text.clone(),
        };
        match call_json::<_, _, Value>(host, services::FS_LOCAL, "edit", &local).await {
            Ok(_) => return Ok(edit_result(&args.path, additions, deletions)),
            Err(error) if service_unavailable(&error, services::FS_LOCAL) => {}
            Err(error) => return Err(error),
        }
    }
    let current = read_workspace(host, &request.session_id, &args.path).await?;
    let updated = apply_edit(&current, &args.old_text, &args.new_text)?;
    let workspace = WriteFileReq {
        session_id: request.session_id.clone(),
        path: args.path.clone(),
        content: updated,
    };
    call_void(host, services::WORKSPACE, "write_file", &workspace).await?;
    Ok(edit_result(&args.path, additions, deletions))
}

fn apply_edit(content: &str, old_text: &str, new_text: &str) -> Result<String, HostError> {
    if !content.contains(old_text) {
        return Err(HostError::new(
            "old_text_not_found",
            "old_text was not found in the file",
        ));
    }
    Ok(content.replacen(old_text, new_text, 1))
}

fn edit_result(path: &str, additions: u32, deletions: u32) -> InvokeToolRes {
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

async fn read_workspace<H: Host>(
    host: &H,
    session_id: &str,
    path: &str,
) -> Result<String, HostError> {
    let request = ReadFileReq {
        session_id: session_id.to_owned(),
        path: path.to_owned(),
    };
    let response: ReadFileRes = call_json(host, services::WORKSPACE, "read_file", &request).await?;
    response.content.ok_or_else(|| not_found(path))
}

fn normalize_prefix(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches("./").trim_start_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.trim_end_matches('/').to_owned()
    }
}

async fn list_files_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: ListArgs = decode_args(&request.arguments)?;
    let path = args.path.unwrap_or_default();
    if let Some(project) = project_info(host, &request.session_id).await {
        let local = LocalFsListReq {
            root: project.root_path,
            path: path.clone(),
            limit: None,
        };
        match call_json::<_, _, LocalFsListRes>(host, services::FS_LOCAL, "list", &local).await {
            Ok(response) => return Ok(list_result(&path, &response.entries)),
            Err(error) if service_unavailable(&error, services::FS_LOCAL) => {}
            Err(error) => return Err(error),
        }
    }
    let prefix = normalize_prefix(&path);
    let workspace = ListFilesReq {
        session_id: request.session_id.clone(),
        prefix: prefix.clone(),
    };
    let response: ListFilesRes =
        call_json(host, services::WORKSPACE, "list_files", &workspace).await?;
    let output = response.files.join("\n");
    let label = if prefix.is_empty() { "." } else { &prefix };
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("Listed {} files under {label}", response.files.len()),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    })
}

fn list_result(path: &str, entries: &[LocalFileEntry]) -> InvokeToolRes {
    let output = entries
        .iter()
        .map(|entry| {
            let kind = if entry.is_dir { "dir" } else { "file" };
            format!("{kind} {} ({} bytes)", entry.path, entry.size_bytes)
        })
        .collect::<Vec<String>>()
        .join("\n");
    InvokeToolRes {
        ok: true,
        summary: format!("Listed {} entries under {path}", entries.len()),
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

async fn search_files_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: SearchArgs = decode_args(&request.arguments)?;
    let path = args.path.unwrap_or_default();
    if let Some(project) = project_info(host, &request.session_id).await {
        let local = LocalFsSearchReq {
            root: project.root_path,
            query: args.query.clone(),
            path: path.clone(),
            limit: Some(200),
        };
        match call_json::<_, _, LocalFsSearchRes>(host, services::FS_LOCAL, "search", &local).await
        {
            Ok(response) => return Ok(search_result(&args.query, &response.hits)),
            Err(error) if service_unavailable(&error, services::FS_LOCAL) => {}
            Err(error) => return Err(error),
        }
    }
    let snapshot = SnapshotReq {
        session_id: request.session_id.clone(),
    };
    let response: SnapshotRes = call_json(host, services::WORKSPACE, "snapshot", &snapshot).await?;
    let prefix = normalize_prefix(&path);
    let hits = scan_snapshot(&response.files, &args.query, &prefix);
    Ok(search_result(&args.query, &hits))
}

fn scan_snapshot(files: &BTreeMap<String, String>, query: &str, prefix: &str) -> Vec<SearchHit> {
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

fn search_result(query: &str, hits: &[SearchHit]) -> InvokeToolRes {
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

async fn run_command_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: RunArgs = decode_args(&request.arguments)?;
    if let Some(project) = project_info(host, &request.session_id).await {
        let local = ShellRunReq {
            cwd: project.root_path,
            command: args.command.clone(),
            timeout_ms: args.timeout_ms,
            session_id: Some(request.session_id.clone()),
            stdin: None,
        };
        match call_json::<_, _, ShellRunRes>(host, services::SHELL_LOCAL, "run", &local).await {
            Ok(response) => return Ok(command_result(&response, args.description.as_deref())),
            Err(error) if service_unavailable(&error, services::SHELL_LOCAL) => {}
            Err(error) => return Err(error),
        }
    }
    let code = CodeModeRunReq {
        session_id: request.session_id.clone(),
        code: args.command,
        language: "shell".to_owned(),
        backend: parse_backend(args.backend.as_deref()),
        timeout_ms: args.timeout_ms,
    };
    let response: CodeModeRunRes = match call_json(host, services::CODEMODE, "run", &code).await {
        Ok(response) => response,
        Err(error) if error.message.contains("SANDBOX_CONTAINER") => {
            return Err(HostError::new(
                "shell_unavailable",
                "Container compute is not configured on this cloud runtime. Use isolate commands, code_exec, or switch this thread to This machine.",
            ));
        }
        Err(error) => return Err(error),
    };
    Ok(code_result(&response, args.description.as_deref()))
}

fn command_result(response: &ShellRunRes, description: Option<&str>) -> InvokeToolRes {
    let summary = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || format!("Command exited with code {}", response.exit_code),
            str::to_owned,
        );
    InvokeToolRes {
        ok: response.exit_code == 0,
        summary,
        output: combine_output(&response.stdout, &response.stderr),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("local".to_owned()),
        exit_code: Some(response.exit_code),
    }
}

async fn code_exec_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let args: CodeArgs = decode_args(&request.arguments)?;
    let code = CodeModeRunReq {
        session_id: request.session_id.clone(),
        code: args.code,
        language: args.language.unwrap_or_else(|| "nacho-script".to_owned()),
        backend: parse_backend(args.backend.as_deref()),
        timeout_ms: args.timeout_ms,
    };
    let response: CodeModeRunRes = call_json(host, services::CODEMODE, "run", &code).await?;
    Ok(code_result(&response, args.description.as_deref()))
}

fn code_result(response: &CodeModeRunRes, description: Option<&str>) -> InvokeToolRes {
    let summary = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || format!("Code exited with code {}", response.exit_code),
            str::to_owned,
        );
    InvokeToolRes {
        ok: response.exit_code == 0,
        summary,
        output: combine_output(&response.stdout, &response.stderr),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: (!response.backend_used.is_empty()).then(|| response.backend_used.clone()),
        exit_code: Some(response.exit_code),
    }
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (_, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

async fn external_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let tools = store::list_tools(host).await;
    let Some(tool) = tools
        .into_iter()
        .find(|tool| tool.def.name == request.tool_name)
    else {
        return Err(HostError::new(
            "unknown_tool",
            format!("tool {} is not registered", request.tool_name),
        ));
    };
    let input = json!({
        "session_id": request.session_id,
        "tool_name": request.tool_name,
        "arguments": request.arguments
    });
    let value = host.call(&tool.service, "invoke_tool", input).await?;
    Ok(
        match serde_json::from_value::<InvokeToolRes>(value.clone()) {
            Ok(response) => response,
            Err(_) => InvokeToolRes {
                ok: true,
                summary: format!("{} completed", request.tool_name),
                output: value.to_string(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
            },
        },
    )
}

pub(crate) fn failure(message: impl Into<String>) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: "tool failed".to_owned(),
        output: message.into(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}

fn not_found(path: &str) -> HostError {
    HostError::new("file_not_found", format!("file not found: {path}"))
}

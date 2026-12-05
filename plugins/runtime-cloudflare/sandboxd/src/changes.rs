use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::state::{
    AppState, MAX_SYNC_FILE_BYTES, hash_bytes, scan_workspace_hashes, should_skip_rel,
};

#[derive(Debug, Clone, Serialize)]
pub struct DiffLine {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_no: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GitChangedFile {
    pub path: String,
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GitStatusSummary {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub files: Vec<GitChangedFile>,
    pub total_additions: u32,
    pub total_deletions: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct GitFileDiff {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangesPayload {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub files: BTreeMap<String, String>,
    pub deleted_files: Vec<String>,
    pub status: GitStatusSummary,
    pub diffs: BTreeMap<String, GitFileDiff>,
}

pub async fn get_changes(
    State(state): State<AppState>,
) -> Result<Json<ChangesPayload>, (StatusCode, Json<Value>)> {
    let _ws_guard = state.workspace_lock.read().await;
    let before = state.workspace_id().await;
    let mut payload = collect_changes_raw(&state).await;
    let after = state.workspace_id().await;
    if before != after {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "workspace_changed",
                "message": "workspace identity changed while collecting changes"
            })),
        ));
    }
    payload.workspace_id = before;
    Ok(Json(payload))
}

pub async fn collect_delta(
    state: &AppState,
) -> (BTreeMap<String, String>, Vec<String>) {
    let payload = collect_changes_raw(state).await;
    (payload.files, payload.deleted_files)
}

async fn collect_changes_raw(state: &AppState) -> ChangesPayload {
    if state.workspace_dir.join(".git").exists() {
        return collect_git_changes(&state.workspace_dir).await;
    }
    collect_hash_changes(state).await
}

struct ChangeAcc {
    files: BTreeMap<String, String>,
    deleted_files: Vec<String>,
    changed: Vec<GitChangedFile>,
    diffs: BTreeMap<String, GitFileDiff>,
    total_add: u32,
    total_del: u32,
}

impl ChangeAcc {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            deleted_files: Vec::new(),
            changed: Vec::new(),
            diffs: BTreeMap::new(),
            total_add: 0,
            total_del: 0,
        }
    }

    fn record_deleted(&mut self, rel: String) {
        self.deleted_files.push(rel.clone());
        self.changed.push(GitChangedFile {
            path: rel,
            status: "D".to_owned(),
            additions: 0,
            deletions: 0,
        });
    }

    fn record_file(&mut self, rel: String, status: String, content: String, diff: GitFileDiff) {
        self.total_add += diff.additions;
        self.total_del += diff.deletions;
        self.changed.push(GitChangedFile {
            path: rel.clone(),
            status,
            additions: diff.additions,
            deletions: diff.deletions,
        });
        self.diffs.insert(rel.clone(), diff);
        self.files.insert(rel, content);
    }

    fn finish(self, source: &str, is_repo: bool, branch: Option<String>) -> ChangesPayload {
        ChangesPayload {
            source: source.to_owned(),
            workspace_id: None,
            files: self.files,
            deleted_files: self.deleted_files,
            status: GitStatusSummary {
                is_repo,
                branch,
                files: self.changed,
                total_additions: self.total_add,
                total_deletions: self.total_del,
            },
            diffs: self.diffs,
        }
    }
}

async fn collect_git_changes(root: &Path) -> ChangesPayload {
    let branch = git_stdout(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .await
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let porcelain = git_stdout(root, &["status", "--porcelain", "-uall"])
        .await
        .unwrap_or_default();
    let mut acc = ChangeAcc::new();
    for line in porcelain.lines() {
        let Some((status_tag, rel)) = parse_porcelain_line(line) else {
            continue;
        };
        if should_skip_rel(&rel) {
            continue;
        }
        let full = root.join(&rel);
        if status_tag == "D" || !full.exists() {
            acc.record_deleted(rel);
            continue;
        }
        if let Some(content) = read_syncable_text(&full) {
            let diff = build_file_diff(root, &rel, &status_tag, &content).await;
            acc.record_file(rel, status_tag, content, diff);
        }
    }
    acc.finish("container_git", true, branch)
}

fn read_syncable_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SYNC_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn parse_porcelain_line(line: &str) -> Option<(String, String)> {
    if line.len() < 4 {
        return None;
    }
    let code = &line[..2];
    let raw_path = line[3..].trim();
    let path = raw_path
        .rsplit_once(" -> ")
        .map_or(raw_path, |(_, next)| next)
        .trim_matches('"')
        .to_owned();
    let status = if code.contains('?') {
        "A"
    } else if code.contains('D') {
        "D"
    } else if code.contains('A') {
        "A"
    } else {
        "M"
    };
    Some((status.to_owned(), path))
}

async fn build_file_diff(root: &Path, rel: &str, status: &str, content: &str) -> GitFileDiff {
    if status == "A" {
        let lines: Vec<DiffLine> = content
            .lines()
            .enumerate()
            .take(400)
            .map(|(i, line)| DiffLine {
                kind: "add".to_owned(),
                line_no: Some(i as u32 + 1),
                text: line.to_owned(),
            })
            .collect();
        let additions = content.lines().count() as u32;
        return GitFileDiff {
            path: rel.to_owned(),
            additions,
            deletions: 0,
            lines,
        };
    }
    let raw = git_stdout(root, &["diff", "--no-color", "--", rel])
        .await
        .unwrap_or_default();
    parse_unified_diff(rel, &raw)
}

fn parse_unified_diff(path: &str, raw: &str) -> GitFileDiff {
    let mut lines = Vec::new();
    let mut additions = 0_u32;
    let mut deletions = 0_u32;
    let mut new_line = 0_u32;
    for line in raw.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") || line.starts_with("index ") {
            continue;
        }
        if line.starts_with("@@") {
            if let Some(n) = parse_hunk_new_start(line) {
                new_line = n;
            }
            lines.push(DiffLine {
                kind: "context".to_owned(),
                line_no: None,
                text: line.to_owned(),
            });
        } else if let Some(rest) = line.strip_prefix('+') {
            additions += 1;
            lines.push(DiffLine {
                kind: "add".to_owned(),
                line_no: Some(new_line),
                text: rest.to_owned(),
            });
            new_line += 1;
        } else if let Some(rest) = line.strip_prefix('-') {
            deletions += 1;
            lines.push(DiffLine {
                kind: "remove".to_owned(),
                line_no: None,
                text: rest.to_owned(),
            });
        } else if let Some(rest) = line.strip_prefix(' ') {
            lines.push(DiffLine {
                kind: "context".to_owned(),
                line_no: Some(new_line),
                text: rest.to_owned(),
            });
            new_line += 1;
        }
    }
    GitFileDiff {
        path: path.to_owned(),
        additions,
        deletions,
        lines,
    }
}

fn parse_hunk_new_start(header: &str) -> Option<u32> {
    let plus = header.split('+').nth(1)?;
    let num = plus.split([',', ' ']).next()?;
    num.parse().ok()
}

async fn collect_hash_changes(state: &AppState) -> ChangesPayload {
    let baseline = state.baseline_hashes().await;
    let current = scan_workspace_hashes(&state.workspace_dir);
    let mut acc = ChangeAcc::new();
    for (rel, hash) in &current {
        if baseline.get(rel) != Some(hash)
            && let Some(content) = read_syncable_text(&state.workspace_dir.join(rel))
        {
            let status = if baseline.contains_key(rel) { "M" } else { "A" };
            let diff = added_file_diff(rel, &content);
            acc.record_file(rel.clone(), status.to_owned(), content, diff);
        }
    }
    for rel in baseline.keys() {
        let full = state.workspace_dir.join(rel);
        let still_present = full.exists()
            && fs::read(&full)
                .ok()
                .is_some_and(|b| current.contains_key(rel) || hash_bytes(&b) == baseline[rel]);
        if !still_present {
            acc.record_deleted(rel.clone());
        }
    }
    acc.finish("container_fs", false, None)
}

fn added_file_diff(rel: &str, content: &str) -> GitFileDiff {
    let additions = content.lines().count() as u32;
    let lines = content
        .lines()
        .enumerate()
        .take(400)
        .map(|(i, l)| DiffLine {
            kind: "add".to_owned(),
            line_no: Some(i as u32 + 1),
            text: l.to_owned(),
        })
        .collect();
    GitFileDiff {
        path: rel.to_owned(),
        additions,
        deletions: 0,
        lines,
    }
}

async fn git_stdout(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

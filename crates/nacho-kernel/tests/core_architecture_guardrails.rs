#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const ALLOWED_CORE_CRATES: [&str; 8] = [
    "nacho-contracts",
    "nacho-gpui",
    "nacho-host-local",
    "nacho-kernel",
    "nacho-sdk",
    "nacho-tui",
    "nacho-web",
    "nacho-wit",
];

const FORBIDDEN_VENDOR_TOKENS: [&str; 10] = [
    "cloudflare",
    "wrangler",
    "hetzner",
    "digitalocean",
    "vercel",
    "marketplace",
    "cloud_auth",
    "cloudonboarding",
    "workers.dev",
    "models.dev",
];

const FORBIDDEN_PROVIDER_TOKENS: [&str; 6] = [
    "ollama",
    "deepseek",
    "openrouter",
    "anthropic",
    "openai",
    "gemini",
];

const FORBIDDEN_LOCKOUT_TOKENS: [&str; 5] = [
    "protected_plugins",
    "is_protected",
    "cannot unload",
    "cannot disable",
    "core_protected",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    collect_files(dir, &["rs"], &["target"], out);
}

fn collect_files(dir: &Path, extensions: &[&str], skip_dirs: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| skip_dirs.contains(&name))
            {
                continue;
            }
            collect_files(&path, extensions, skip_dirs, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| extensions.contains(&ext))
        {
            out.push(path);
        }
    }
}

fn non_test_prefix(content: &str) -> &str {
    content.split("#[cfg(test)]").next().unwrap_or(content)
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn scan_forbidden(
    root: &Path,
    files: &[PathBuf],
    tokens: &[&str],
    skip_tests: bool,
    allow: impl Fn(&str, &str) -> bool,
) -> Vec<String> {
    let mut violations = Vec::new();
    for path in files {
        let rel = rel_path(root, path);
        if skip_tests && rel.ends_with("/tests.rs") {
            continue;
        }
        let content = fs::read_to_string(path).expect("read source");
        let body = if skip_tests {
            non_test_prefix(&content)
        } else {
            &content
        };
        for (idx, line) in body.lines().enumerate() {
            let lower = line.to_ascii_lowercase();
            for token in tokens {
                if lower.contains(token) && !allow(&rel, &lower) {
                    violations.push(format!("{rel}:{} matched forbidden `{token}`", idx + 1));
                }
            }
        }
    }
    violations
}

#[test]
fn crates_directory_only_contains_core_primitives() {
    let root = repo_root();
    let crates_dir = root.join("crates");
    let expected: BTreeSet<String> = ALLOWED_CORE_CRATES.iter().map(|s| (*s).to_owned()).collect();
    let actual: BTreeSet<String> = fs::read_dir(&crates_dir)
        .expect("read crates/")
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    assert_eq!(
        actual, expected,
        "crates/ may only contain core primitive crates; put hosts, providers, and features under plugins/"
    );
}

#[test]
fn kernel_and_contracts_have_zero_plugin_or_io_dependencies() {
    let root = repo_root();
    let forbidden_deps = [
        "plugins/",
        "reqwest",
        "rusqlite",
        "axum",
        "wasmtime",
        "gpui",
        "worker",
    ];
    let mut violations = Vec::new();
    for manifest in [
        "crates/nacho-kernel/Cargo.toml",
        "crates/nacho-contracts/Cargo.toml",
    ] {
        let content = fs::read_to_string(root.join(manifest)).expect("read Cargo.toml");
        for (idx, line) in content.lines().enumerate() {
            let lower = line.to_ascii_lowercase();
            for dep in forbidden_deps {
                if lower.contains(dep) {
                    violations.push(format!("{manifest}:{} forbidden dependency `{dep}`", idx + 1));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Core kernel/contracts dependency violation:\n{}",
        violations.join("\n")
    );
}

#[test]
fn core_crates_and_capabilities_contain_no_vendor_or_marketplace_leakage() {
    let root = repo_root();
    let dirs = [
        "crates/nacho-wit/src",
        "crates/nacho-contracts/src",
        "crates/nacho-kernel/src",
        "crates/nacho-sdk/src",
        "crates/nacho-gpui/src",
        "crates/nacho-tui/src",
        "crates/nacho-web/src",
        "crates/nacho-host-local/src/capabilities",
    ];
    let mut files = Vec::new();
    for dir in dirs {
        collect_rs_files(&root.join(dir), &mut files);
    }
    let mut violations = scan_forbidden(
        &root,
        &files,
        &FORBIDDEN_VENDOR_TOKENS,
        false,
        |rel, line| {
            rel == "crates/nacho-host-local/src/capabilities/workspace_local.rs"
                && line.contains("\".wrangler\"")
        },
    );
    let provider_violations = scan_forbidden(
        &root,
        &files,
        &FORBIDDEN_PROVIDER_TOKENS,
        false,
        |_, _| false,
    );
    violations.extend(provider_violations);
    assert!(
        violations.is_empty(),
        "Vendor/provider leakage in core crates:\n{}",
        violations.join("\n")
    );
}

#[test]
fn generic_registries_and_ui_plugins_avoid_vendor_hardcoding() {
    let root = repo_root();
    let dirs = [
        "plugins/runtime-registry/src",
        "plugins/accounts/src",
        "plugins/ui-registry/src",
        "plugins/ui-shell/src",
        "plugins/ui-sidebar/src",
        "plugins/ui-conversation/src",
        "plugins/ui-workbench/src",
    ];
    let mut files = Vec::new();
    for dir in dirs {
        collect_rs_files(&root.join(dir), &mut files);
    }
    let mut tokens = FORBIDDEN_VENDOR_TOKENS.to_vec();
    tokens.push("ollama");
    let mut violations = scan_forbidden(&root, &files, &tokens, true, |_, _| false);
    let mut provider_registry_files = Vec::new();
    collect_rs_files(&root.join("plugins/providers/src"), &mut provider_registry_files);
    violations.extend(scan_forbidden(
        &root,
        &provider_registry_files,
        &FORBIDDEN_VENDOR_TOKENS,
        true,
        |_, _| false,
    ));
    violations.extend(scan_forbidden(
        &root,
        &provider_registry_files,
        &FORBIDDEN_PROVIDER_TOKENS,
        true,
        |_, _| false,
    ));
    let mut all_generic_files = files;
    all_generic_files.extend(provider_registry_files);
    violations.extend(scan_forbidden(
        &root,
        &all_generic_files,
        &["https://", "http://"],
        true,
        |_, line| line.contains("example.com") || line.contains("localhost"),
    ));
    assert!(
        violations.is_empty(),
        "Vendor hardcoding in generic registry/UI plugin:\n{}",
        violations.join("\n")
    );
}

#[test]
fn gpui_renderer_has_no_domain_or_plugin_id_coupling() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/nacho-gpui/src"), &mut files);
    let forbidden_ids = [
        "chat-scroll",
        "assistant-live-stream",
        "exec-live-stream",
        "service.ui.",
        "nacho.ui.",
    ];
    let violations = scan_forbidden(&root, &files, &forbidden_ids, true, |_, _| false);
    assert!(
        violations.is_empty(),
        "GPUI renderer must not hardcode domain or plugin IDs:\n{}",
        violations.join("\n")
    );
}

#[test]
fn tui_renderer_has_no_domain_or_plugin_id_coupling() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/nacho-tui/src"), &mut files);
    let forbidden_ids = [
        "chat-scroll",
        "assistant-live-stream",
        "exec-live-stream",
        "service.ui.",
        "nacho.ui.",
    ];
    let violations = scan_forbidden(&root, &files, &forbidden_ids, true, |_, _| false);
    assert!(
        violations.is_empty(),
        "TUI renderer must not hardcode domain or plugin IDs:\n{}",
        violations.join("\n")
    );
}

#[test]
fn web_renderer_has_no_domain_or_plugin_id_coupling() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_files(
        &root.join("crates/nacho-web"),
        &["rs", "js", "css", "html"],
        &["target", "tests", "node_modules"],
        &mut files,
    );
    let mut tokens = vec![
        "chat-scroll",
        "assistant-live-stream",
        "exec-live-stream",
        "service.ui.",
        "nacho.ui.",
    ];
    tokens.extend(FORBIDDEN_VENDOR_TOKENS);
    tokens.extend(FORBIDDEN_PROVIDER_TOKENS);
    let violations = scan_forbidden(&root, &files, &tokens, true, |_, _| false);
    assert!(
        !files.is_empty() && violations.is_empty(),
        "Web renderer must not hardcode domain, plugin, vendor, or provider IDs:\n{}",
        violations.join("\n")
    );
}

#[test]
fn zero_protected_plugin_lockouts_in_kernel_and_control() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates/nacho-kernel/src"), &mut files);
    files.push(root.join("crates/nacho-host-local/src/capabilities/kernel_control.rs"));
    let violations = scan_forbidden(&root, &files, &FORBIDDEN_LOCKOUT_TOKENS, false, |_, _| {
        false
    });
    assert!(
        violations.is_empty(),
        "Protected plugin lockout found:\n{}",
        violations.join("\n")
    );
}

#[test]
fn zero_comments_in_all_rust_sources() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    collect_rs_files(&root.join("plugins"), &mut files);
    let mut violations = Vec::new();
    for path in files {
        let rel = rel_path(&root, &path);
        let content = fs::read_to_string(&path).expect("read rs");
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") {
                violations.push(format!("{rel}:{}: {trimmed}", idx + 1));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Comments are disallowed in Rust files:\n{}",
        violations.join("\n")
    );
}

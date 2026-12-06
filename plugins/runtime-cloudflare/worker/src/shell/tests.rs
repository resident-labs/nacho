use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use nacho_contracts::exec::{ExecBackendHint, ExecRequest};

use super::{command_needs_container, run_stateful};

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("unexpected pending future in sync shell test"),
    }
}

fn req(code: &str, files: Vec<(&str, &str)>) -> ExecRequest {
    ExecRequest {
        session_id: "s1".to_owned(),
        code: code.to_owned(),
        language: "shell".to_owned(),
        workspace_files: files
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
        backend: ExecBackendHint::Auto,
        timeout_ms: 15_000,
        cwd: None,
        hydration: None,
    }
}

#[test]
fn supports_globs_cd_and_env_vars() {
    let request = req(
        "export GREET=hello && cd src && ls *.rs && printf '%s:%s' $GREET $(pwd) && pwd",
        vec![
            ("src/main.rs", "fn main() {}"),
            ("src/lib.rs", "pub fn ok() {}"),
            ("README.md", "hi"),
        ],
    );
    let outcome = block_on(run_stateful(&request, String::new(), BTreeMap::new(), true));
    assert_eq!(outcome.result.exit_code, 0);
    assert_eq!(outcome.cwd, "src");
    assert_eq!(outcome.env.get("GREET").map(String::as_str), Some("hello"));
    assert!(outcome.result.stdout.contains("lib.rs"));
    assert!(outcome.result.stdout.contains("main.rs"));
    assert!(outcome.result.stdout.contains("/workspace/src"));
    assert!(outcome.missing_command.is_none());
}

#[test]
fn supports_dir_glob_and_ls_d() {
    let request = req(
        "ls -d */",
        vec![
            ("crates/a/Cargo.toml", ""),
            ("plugins/b/Cargo.toml", ""),
            (".gitignore", "target/"),
        ],
    );
    let outcome = block_on(run_stateful(&request, String::new(), BTreeMap::new(), true));
    assert_eq!(outcome.result.exit_code, 0);
    assert_eq!(outcome.result.stdout, "crates/\nplugins/");
}

#[test]
fn supports_sed_awk_jq_sort_uniq_cut_tr_diff_xargs_and_test() {
    let files = vec![
        ("data.json", r#"{"items":[{"name":"b"},{"name":"a"},{"name":"a"}]}"#),
        ("a.txt", "one\ntwo\nthree"),
        ("b.txt", "one\nTWO\nthree"),
    ];
    let jq_out = block_on(run_stateful(
        &req("jq -r '.items[].name' data.json | sort | uniq -c", files.clone()),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert_eq!(jq_out.result.exit_code, 0);
    assert!(jq_out.result.stdout.contains("2 a"));
    assert!(jq_out.result.stdout.contains("1 b"));

    let sed_awk = block_on(run_stateful(
        &req("sed 's/two/2/g' a.txt | awk '{print NR,$1}' | cut -d' ' -f2 | tr 'a-z' 'A-Z'", files.clone()),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert_eq!(sed_awk.result.exit_code, 0);
    assert_eq!(sed_awk.result.stdout, "ONE\n2\nTHREE");

    let diff_out = block_on(run_stateful(
        &req("diff -u a.txt b.txt", files.clone()),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert_eq!(diff_out.result.exit_code, 1);
    assert!(diff_out.result.stdout.contains("-two"));
    assert!(diff_out.result.stdout.contains("+TWO"));

    let test_out = block_on(run_stateful(
        &req("[ -f a.txt ] && basename src/a.rs .rs && dirname src/a.rs && realpath a.txt", files.clone()),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert_eq!(test_out.result.exit_code, 0);
    assert_eq!(test_out.result.stdout, "a\nsrc\n/workspace/a.txt");

    let xargs_out = block_on(run_stateful(
        &req("printf 'a.txt\\nb.txt' | xargs -I{} wc -l {}", files),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert_eq!(xargs_out.result.exit_code, 0);
    assert_eq!(xargs_out.result.stdout, "3\n3");
}

#[test]
fn detects_container_escalation_for_cargo_bash_and_host_paths() {
    assert_eq!(
        command_needs_container("cd crates && cargo test --workspace"),
        Some("cargo".to_owned())
    );
    assert_eq!(
        command_needs_container("cat <<'EOF' > a.rs\nfn main(){}\nEOF"),
        Some("heredoc".to_owned())
    );
    assert_eq!(
        command_needs_container("echo $(uname -a)"),
        Some("command-sub".to_owned())
    );
    assert_eq!(
        command_needs_container("cd /tmp && ls"),
        Some("host-fs".to_owned())
    );
    assert_eq!(
        command_needs_container("cat /etc/os-release"),
        Some("host-fs".to_owned())
    );
    assert_eq!(
        command_needs_container("find src -name '*.rs' | sort | wc -l"),
        None
    );
    assert_eq!(
        command_needs_container("ls -d */ 2>/dev/null | head"),
        None
    );
    assert_eq!(
        command_needs_container("curl -sS -o /dev/null -w 'status=%{http_code}\\n' https://example.com; getent hosts google.com || nslookup google.com"),
        None
    );
    let outcome = block_on(run_stateful(
        &req("timeout 120 cargo test | tail -25", vec![]),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert!(outcome.missing_command.is_some());
    assert_eq!(outcome.result.exit_code, 127);
    assert_eq!(outcome.missing_command.as_deref(), Some("timeout"));
}

#[test]
fn handles_stderr_redirection() {
    let merged = block_on(run_stateful(
        &req("cat missing.txt 2>&1", vec![]),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert!(merged.result.stdout.contains("No such file"));
    assert!(merged.result.stderr.is_empty());

    let silenced = block_on(run_stateful(
        &req("cat missing.txt 2>/dev/null", vec![]),
        String::new(),
        BTreeMap::new(),
        true,
    ));
    assert!(silenced.result.stderr.is_empty());
}

#[test]
fn parses_curl_flags_and_dns_targets() {
    let args: Vec<String> = [
        "-sSI",
        "-o",
        "/dev/null",
        "-w",
        "status=%{http_code}\\n",
        "https://example.com",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let spec = super::net::parse_curl_args(&args).expect("curl spec");
    assert_eq!(spec.url, "https://example.com");
    assert_eq!(spec.method, "HEAD");
    assert!(spec.flags.head_only);
    assert_eq!(spec.output_path.as_deref(), Some("/dev/null"));
    assert_eq!(
        super::net::format_write_out("status=%{http_code}\\n", 204, 0, "https://example.com", 42.0),
        "status=204"
    );
    assert_eq!(
        super::net::extract_dns_target("getent", &["hosts".to_owned(), "google.com".to_owned()]),
        Some(("google.com".to_owned(), "A".to_owned()))
    );
    assert_eq!(
        super::net::extract_dns_target("nslookup", &["google.com".to_owned()]),
        Some(("google.com".to_owned(), "A".to_owned()))
    );
}

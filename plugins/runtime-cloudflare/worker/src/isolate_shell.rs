use std::collections::BTreeMap;

use nacho_contracts::exec::{ExecBackendHint, ExecRequest};
use nacho_kernel::KernelError;

use crate::shell::{self, ShellRunOutcome};

pub fn preflight_shell(command: &str, backend: ExecBackendHint) -> Result<(), KernelError> {
    if backend == ExecBackendHint::Container {
        return Err(KernelError::plugin(
            "needs_container",
            "container backend explicitly requested",
        ));
    }
    if backend == ExecBackendHint::Auto
        && let Some(missing) = shell::command_needs_container(command)
    {
        return Err(KernelError::plugin(
            "needs_container",
            format!("command '{missing}' requires full Linux container compute"),
        ));
    }
    Ok(())
}

pub async fn run_isolate_shell(
    req: &ExecRequest,
    cwd: String,
    env: BTreeMap<String, String>,
) -> Result<ShellRunOutcome, KernelError> {
    preflight_shell(&req.code, req.backend)?;
    Ok(shell::run_stateful(req, cwd, env, false).await)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use nacho_contracts::exec::{ExecBackendHint, ExecRequest};
    use nacho_kernel::KernelError;

    use super::{preflight_shell, run_isolate_shell};

    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("unexpected pending future in isolate_shell test"),
        }
    }

    fn shell_req(code: &str, backend: ExecBackendHint) -> ExecRequest {
        ExecRequest {
            session_id: "s1".to_owned(),
            code: code.to_owned(),
            language: "shell".to_owned(),
            workspace_files: BTreeMap::new(),
            backend,
            timeout_ms: 15_000,
            hydration: None,
        }
    }

    #[test]
    fn preflight_returns_needs_container_for_non_builtin_and_explicit_container() {
        let err = preflight_shell("cargo test --workspace", ExecBackendHint::Auto)
            .expect_err("expected needs_container");
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "needs_container"));

        let explicit = preflight_shell("echo hi", ExecBackendHint::Container)
            .expect_err("expected needs_container");
        assert!(
            matches!(explicit, KernelError::Plugin { ref code, .. } if code == "needs_container")
        );

        assert!(preflight_shell("echo hi", ExecBackendHint::Auto).is_ok());
        assert!(preflight_shell("cargo test", ExecBackendHint::Isolate).is_ok());
    }

    #[test]
    fn mid_pipeline_missing_command_returns_127_never_needs_container() {
        let req = shell_req(
            "export TARGET=nonexistent_bin && touch marker.txt && $TARGET",
            ExecBackendHint::Auto,
        );
        let outcome = block_on(run_isolate_shell(&req, String::new(), BTreeMap::new()))
            .expect("begun command must not return needs_container");
        assert_eq!(outcome.result.exit_code, 127);
        assert_eq!(outcome.missing_command.as_deref(), Some("nonexistent_bin"));
        assert!(outcome.result.stderr.contains("nonexistent_bin"));
        assert!(outcome.result.file_changes.contains_key("marker.txt"));
    }

    #[test]
    fn xargs_missing_command_returns_127_never_needs_container() {
        let req = shell_req(
            "touch before.txt && echo custom_tool | xargs -I{} {}",
            ExecBackendHint::Auto,
        );
        let outcome = block_on(run_isolate_shell(&req, String::new(), BTreeMap::new()))
            .expect("xargs mid-pipeline missing command must not return needs_container");
        assert_eq!(outcome.result.exit_code, 127);
        assert_eq!(outcome.missing_command.as_deref(), Some("custom_tool"));
        assert!(outcome.result.file_changes.contains_key("before.txt"));
    }
}

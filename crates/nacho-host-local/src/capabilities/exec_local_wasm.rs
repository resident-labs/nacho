use std::collections::BTreeMap;

use nacho_contracts::exec::{ExecRequest, ExecResult};
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use wasmtime::{Config, Engine, Instance, Linker, Module, Store};
use wasmtime_wasi::WasiCtxBuilder;
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::p2::pipe::MemoryOutputPipe;

const PLUGIN_ID: &str = "nacho.host.exec-local-wasm";
const BACKEND: &str = "local-wasm";
const FUEL: u64 = 1_000_000;
const MAX_OUTPUT: usize = 1 << 20;

pub struct LocalWasmExecPlugin;

impl LocalWasmExecPlugin {
    pub fn new() -> Self {
        Self
    }

    fn execute(&self, input: Payload) -> Result<Payload, KernelError> {
        let request: ExecRequest = input.parse_json()?;
        if request
            .cwd
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
        {
            return Err(KernelError::plugin(
                "invalid_cwd",
                "local wasm exec does not support explicit cwd",
            ));
        }
        let result = match request.language.as_str() {
            "wat" | "wasm" => run_wasm(&request.code)?,
            "nacho-script" | "js" | "shell" => run_script(&request),
            other => {
                return Err(KernelError::plugin(
                    "unsupported_language",
                    format!("unsupported language: {other}"),
                ));
            }
        };
        Payload::json(&result)
    }
}

impl Default for LocalWasmExecPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for LocalWasmExecPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::EXEC.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for service in self.describe().provides {
                ctx.provide_service(service)?;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != services::EXEC {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            match method {
                "exec" => self.execute(input),
                other => Err(KernelError::plugin(
                    "unknown_method",
                    format!("unknown exec method: {other}"),
                )),
            }
        })
    }
}

fn run_wasm(code: &str) -> Result<ExecResult, KernelError> {
    let mut config = Config::new();
    config.consume_fuel(true);
    let engine = Engine::new(&config).map_err(wasm_err)?;
    let module = Module::new(&engine, code.as_bytes()).map_err(wasm_err)?;
    let stdout = MemoryOutputPipe::new(MAX_OUTPUT);
    let stderr = MemoryOutputPipe::new(MAX_OUTPUT);
    let wasi = WasiCtxBuilder::new()
        .stdout(stdout.clone())
        .stderr(stderr.clone())
        .build_p1();
    let mut linker: Linker<WasiP1Ctx> = Linker::new(&engine);
    wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |ctx| ctx).map_err(wasm_err)?;
    let mut store = Store::new(&engine, wasi);
    store.set_fuel(FUEL).map_err(wasm_err)?;
    let instance = linker.instantiate(&mut store, &module).map_err(wasm_err)?;
    let (exit_code, trap) = invoke(&instance, &mut store);
    let mut stderr_text = capture(&stderr);
    if let Some(message) = trap {
        stderr_text.push_str(&message);
    }
    Ok(ExecResult {
        stdout: capture(&stdout),
        stderr: stderr_text,
        exit_code,
        file_changes: BTreeMap::new(),
        deleted_files: Vec::new(),
        backend_used: BACKEND.to_owned(),
    })
}

fn invoke(instance: &Instance, store: &mut Store<WasiP1Ctx>) -> (i32, Option<String>) {
    match entry_call(instance, store) {
        Ok(code) => (code, None),
        Err(error) => match error.downcast_ref::<wasmtime_wasi::I32Exit>() {
            Some(exit) => (exit.0, None),
            None => (1, Some(trap_message(&error))),
        },
    }
}

fn trap_message(error: &wasmtime::Error) -> String {
    let mut message = format!("wasm trap: {error}");
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    message
}

fn entry_call(
    instance: &Instance,
    store: &mut Store<WasiP1Ctx>,
) -> Result<i32, wasmtime::Error> {
    if let Ok(start) = instance.get_typed_func::<(), ()>(&mut *store, "_start") {
        start.call(&mut *store, ())?;
        return Ok(0);
    }
    let main = instance.get_typed_func::<(), i32>(&mut *store, "main")?;
    main.call(&mut *store, ())
}

fn capture(pipe: &MemoryOutputPipe) -> String {
    String::from_utf8_lossy(&pipe.contents()).into_owned()
}

fn run_script(request: &ExecRequest) -> ExecResult {
    let mut workspace = Workspace::new(&request.workspace_files);
    let (stdout, stderr, exit_code) = match workspace.run(&request.code) {
        Ok(output) => (output, String::new(), 0),
        Err(message) => (String::new(), message, 1),
    };
    let (file_changes, deleted_files) = workspace.diff();
    ExecResult {
        stdout,
        stderr,
        exit_code,
        file_changes,
        deleted_files,
        backend_used: BACKEND.to_owned(),
    }
}

struct Workspace {
    initial: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
}

impl Workspace {
    fn new(initial: &BTreeMap<String, String>) -> Self {
        Self {
            initial: initial.clone(),
            files: initial.clone(),
        }
    }

    fn run(&mut self, code: &str) -> Result<String, String> {
        let mut output = String::new();
        for raw in code.lines() {
            let line = raw.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            output.push_str(&self.apply_line(line.trim_start())?);
        }
        Ok(output)
    }

    fn apply_line(&mut self, line: &str) -> Result<String, String> {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        match command {
            "write" => self.mutate(rest, false),
            "append" => self.mutate(rest, true),
            "read" | "cat" => self.read(rest),
            "rm" => self.remove(rest),
            "ls" => Ok(self.list()),
            "echo" => Ok(format!("{rest}\n")),
            other => Err(format!("unknown command: {other}")),
        }
    }

    fn mutate(&mut self, args: &str, append: bool) -> Result<String, String> {
        let (path, content) = args.split_once(' ').unwrap_or((args, ""));
        let path = checked_path(path)?;
        if append {
            self.files
                .entry(path.to_owned())
                .or_default()
                .push_str(content);
        } else {
            self.files.insert(path.to_owned(), content.to_owned());
        }
        Ok(String::new())
    }

    fn read(&self, args: &str) -> Result<String, String> {
        let path = checked_path(args)?;
        match self.files.get(path) {
            Some(content) => Ok(format!("{content}\n")),
            None => Err(format!("no such file: {path}")),
        }
    }

    fn remove(&mut self, args: &str) -> Result<String, String> {
        let path = checked_path(args)?;
        match self.files.remove(path) {
            Some(_) => Ok(String::new()),
            None => Err(format!("no such file: {path}")),
        }
    }

    fn list(&self) -> String {
        let mut output: String = self.files.keys().map(|key| format!("{key}\n")).collect();
        if output.is_empty() {
            output.push_str("(empty)\n");
        }
        output
    }

    fn diff(&self) -> (BTreeMap<String, String>, Vec<String>) {
        let changes = self
            .files
            .iter()
            .filter(|(path, content)| self.initial.get(*path) != Some(*content))
            .map(|(path, content)| (path.clone(), content.clone()))
            .collect();
        let deleted = self
            .initial
            .keys()
            .filter(|path| !self.files.contains_key(*path))
            .cloned()
            .collect();
        (changes, deleted)
    }
}

fn checked_path(path: &str) -> Result<&str, String> {
    let path = path.trim();
    if path.is_empty() || path.starts_with('/') || path.contains("..") || path.contains('\\') {
        return Err(format!("unsafe workspace path: {path}"));
    }
    Ok(path)
}

fn wasm_err(error: impl std::fmt::Display) -> KernelError {
    KernelError::plugin("wasm_exec", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nacho_contracts::exec::ExecBackendHint;

    fn request(language: &str, code: &str) -> ExecRequest {
        ExecRequest {
            session_id: "test".to_owned(),
            code: code.to_owned(),
            language: language.to_owned(),
            workspace_files: BTreeMap::new(),
            backend: ExecBackendHint::LocalWasm,
            timeout_ms: 1_000,
            cwd: None,
            hydration: None,
        }
    }

    #[test]
    fn wasm_start_prints_through_wasi_stdout() {
        let wat = r#"
            (module
              (import "wasi_snapshot_preview1" "fd_write"
                (func $write (param i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 16) "hi\n")
              (func (export "_start")
                (i32.store (i32.const 0) (i32.const 16))
                (i32.store (i32.const 4) (i32.const 3))
                (drop (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))))
        "#;
        let result = run_wasm(wat).unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "hi\n");
        assert_eq!(result.backend_used, "local-wasm");
        assert!(result.file_changes.is_empty());
    }

    #[test]
    fn wasm_main_returns_exit_code_and_loops_exhaust_fuel() {
        let result = run_wasm("(module (func (export \"main\") (result i32) i32.const 42))").unwrap();
        assert_eq!(result.exit_code, 42);

        let spin = r#"
            (module
              (func (export "main") (result i32)
                (loop $spin (br $spin))
                (i32.const 0)))
        "#;
        let trapped = run_wasm(spin).unwrap();
        assert_eq!(trapped.exit_code, 1);
        assert!(trapped.stderr.contains("fuel"), "{}", trapped.stderr);
    }

    #[test]
    fn script_applies_workspace_diff() {
        let mut req = request(
            "nacho-script",
            "write notes.txt hello\nappend notes.txt world\nrm old.txt\nls\necho done",
        );
        req.workspace_files
            .insert("old.txt".to_owned(), "bye".to_owned());
        let result = run_script(&req);
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            result.file_changes.get("notes.txt").map(String::as_str),
            Some("helloworld")
        );
        assert_eq!(result.deleted_files, vec!["old.txt".to_owned()]);
        assert!(result.stdout.contains("notes.txt"));
        assert!(result.stdout.contains("done"));
    }

    #[test]
    fn script_rejects_unsafe_paths() {
        for code in [
            "write ../escape x",
            "write /etc/passwd x",
            "read ..\\secret",
            "rm ",
        ] {
            let result = run_script(&request("shell", code));
            assert_eq!(result.exit_code, 1);
            assert!(!result.stderr.is_empty());
            assert!(result.file_changes.is_empty());
            assert!(result.deleted_files.is_empty());
        }
    }

    #[test]
    fn script_reads_existing_workspace_files() {
        let mut req = request("js", "cat input.txt\nappend input.txt !");
        req.workspace_files
            .insert("input.txt".to_owned(), "body".to_owned());
        let result = run_script(&req);
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "body\n");
        assert_eq!(
            result.file_changes.get("input.txt").map(String::as_str),
            Some("body!")
        );
    }

    #[test]
    fn execute_rejects_explicit_cwd_with_invalid_cwd() {
        let plugin = LocalWasmExecPlugin::new();
        let mut req = request("shell", "echo hi");
        req.cwd = Some("sub/dir".to_owned());
        let payload = Payload::json(&req).unwrap();
        let err = plugin.execute(payload).unwrap_err();
        assert!(matches!(
            err,
            KernelError::Plugin { ref code, .. } if code == "invalid_cwd"
        ));
    }
}
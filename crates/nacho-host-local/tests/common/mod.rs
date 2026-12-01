use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> Result<PathBuf, Box<dyn Error>> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot resolve repo root".into())
}

pub fn build_wasm_plugin(
    crate_dir: &str,
    artifact_name: &str,
    out_tag: &str,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let root = repo_root()?;
    let manifest = root.join(crate_dir).join("Cargo.toml");
    let target_dir = root.join("target").join("wasm-test-builds").join(out_tag);

    let output = Command::new("cargo")
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target")
        .arg("wasm32-wasip2")
        .arg("--target-dir")
        .arg(&target_dir)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "failed to build wasm plugin {crate_dir} ({out_tag}):\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let wasm_path = target_dir
        .join("wasm32-wasip2")
        .join("debug")
        .join(format!("{artifact_name}.wasm"));
    Ok(std::fs::read(&wasm_path)?)
}

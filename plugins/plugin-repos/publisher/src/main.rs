mod bundles;
mod crypto;
mod scan;

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use crypto::{
    RepoIndexPayload, RepoMeta, SignedRepoIndex, encode_hex, fingerprint, generate_keypair,
    sign_payload, signing_key_from_hex, verify_signed,
};
use scan::{ScanConfig, scan_plugins};

fn main() {
    let args: Vec<String> = env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("keygen") => cmd_keygen(),
        Some("build-index") => cmd_build_index(&args[2..]),
        Some("resign") => cmd_resign(&args[2..]),
        Some("verify") => cmd_verify(&args[2..]),
        _ => Err("usage: nacho-plugin-publisher <keygen|build-index|resign|verify>".to_owned()),
    };
    if let Err(err) = result {
        eprintln!("error: {err}");
        process::exit(1);
    }
}

fn cmd_keygen() -> Result<(), String> {
    let (priv_hex, pub_hex, fp) = generate_keypair()?;
    let output = serde_json::json!({
        "private_key": priv_hex,
        "public_key": pub_hex,
        "fingerprint": fp
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&output).map_err(|err| err.to_string())?
    );
    Ok(())
}

fn cmd_build_index(args: &[String]) -> Result<(), String> {
    let plugins_dir = flag(args, "--plugins-dir").unwrap_or_else(|| "plugins".to_owned());
    let artifacts_dir = flag(args, "--artifacts-dir")
        .ok_or_else(|| "missing --artifacts-dir".to_owned())?;
    let release_base_url = flag(args, "--release-base-url")
        .ok_or_else(|| "missing --release-base-url".to_owned())?;
    let repo_url = flag(args, "--repo-url")
        .unwrap_or_else(|| "https://repo.nachoapp.dev".to_owned());
    let repo_name = flag(args, "--repo-name").unwrap_or_else(|| "Nacho Official".to_owned());
    let repo_owner = flag(args, "--repo-owner").unwrap_or_else(|| "Ola Hulleberg".to_owned());
    let repo_desc = flag(args, "--repo-description").unwrap_or_else(|| {
        "Official signed WASM plugin repository for Nacho.".to_owned()
    });
    let source_base_url = flag(args, "--source-base-url")
        .unwrap_or_else(|| "https://github.com/OlaHulleberg/nacho/tree/main/plugins".to_owned());
    let min_contracts_version =
        flag(args, "--min-contracts-version").unwrap_or_else(|| "0.1.0".to_owned());
    let out_path = flag(args, "--out").ok_or_else(|| "missing --out".to_owned())?;
    let auth = load_auth_config(args)?;
    let (auth_asset_urls, auth_accept) = load_github_release_assets(args)?;
    let signing_key = signing_key_from_hex(&load_signing_key(args)?)?;
    let pub_bytes = signing_key.verifying_key().to_bytes();
    let plugins = scan_plugins(&ScanConfig {
        plugins_dir,
        artifacts_dir,
        release_base_url,
        source_base_url,
        min_contracts_version,
        auth_asset_urls,
        auth_accept,
    })?;
    let bundles = match flag(args, "--bundles") {
        Some(path) => bundles::load_bundles(&path, &plugins)?,
        None => Vec::new(),
    };
    let payload = RepoIndexPayload {
        format_version: 1,
        repo: RepoMeta {
            name: repo_name,
            owner: repo_owner,
            description: repo_desc,
            url: repo_url,
            public_key: encode_hex(&pub_bytes),
            auth,
        },
        generated_at: iso_timestamp(),
        plugins,
        bundles,
    };
    let signed = sign_payload(payload, &signing_key)?;
    let json = serde_json::to_string_pretty(&signed).map_err(|err| err.to_string())?;
    fs::write(&out_path, json).map_err(|err| format!("write {out_path}: {err}"))?;
    println!(
        "signed {} plugins, {} bundles -> {} (fingerprint: {})",
        signed.plugins.len(),
        signed.bundles.len(),
        out_path,
        fingerprint(&pub_bytes)
    );
    Ok(())
}

fn cmd_resign(args: &[String]) -> Result<(), String> {
    let path = args
        .first()
        .ok_or_else(|| "usage: nacho-plugin-publisher resign <index.json> [--repo-url URL]".to_owned())?;
    let raw = fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    let index: SignedRepoIndex =
        serde_json::from_str(&raw).map_err(|err| format!("parse {path}: {err}"))?;
    let key_hex = load_signing_key(&args[1..])?;
    let signing_key = signing_key_from_hex(&key_hex)?;
    let pub_bytes = signing_key.verifying_key().to_bytes();
    let mut repo = index.repo;
    if let Some(url) = flag(&args[1..], "--repo-url") {
        repo.url = url;
    }
    if let Some(owner) = flag(&args[1..], "--repo-owner") {
        repo.owner = owner;
    }
    repo.public_key = encode_hex(&pub_bytes);
    let payload = RepoIndexPayload {
        format_version: index.format_version,
        repo,
        generated_at: iso_timestamp(),
        plugins: index.plugins,
        bundles: index.bundles,
    };
    let signed = sign_payload(payload, &signing_key)?;
    let json = serde_json::to_string_pretty(&signed).map_err(|err| err.to_string())?;
    fs::write(path, json).map_err(|err| format!("write {path}: {err}"))?;
    println!(
        "resigned {} plugins, {} bundles -> {} (url: {}, fingerprint: {})",
        signed.plugins.len(),
        signed.bundles.len(),
        path,
        signed.repo.url,
        fingerprint(&pub_bytes)
    );
    Ok(())
}

fn cmd_verify(args: &[String]) -> Result<(), String> {
    let path = args
        .first()
        .ok_or_else(|| "usage: nacho-plugin-publisher verify <index.json>".to_owned())?;
    let raw = fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    let index: SignedRepoIndex =
        serde_json::from_str(&raw).map_err(|err| format!("parse {path}: {err}"))?;
    let fp = verify_signed(&index)?;
    println!(
        "OK: {} ({} plugins, {} bundles, fingerprint: {})",
        index.repo.name,
        index.plugins.len(),
        index.bundles.len(),
        fp
    );
    Ok(())
}

fn load_auth_config(args: &[String]) -> Result<Option<serde_json::Value>, String> {
    let Some(path) = flag(args, "--auth-config") else {
        return Ok(None);
    };
    let raw = fs::read_to_string(&path).map_err(|err| format!("read {path}: {err}"))?;
    let val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|err| format!("parse {path}: {err}"))?;
    Ok(Some(val))
}

fn load_github_release_assets(
    args: &[String],
) -> Result<(BTreeMap<String, String>, Option<String>), String> {
    let Some(path) = flag(args, "--github-release-json") else {
        return Ok((BTreeMap::new(), None));
    };
    let raw = fs::read_to_string(&path).map_err(|err| format!("read {path}: {err}"))?;
    let val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|err| format!("parse {path}: {err}"))?;
    let mut map = BTreeMap::new();
    if let Some(assets) = val.get("assets").and_then(serde_json::Value::as_array) {
        for asset in assets {
            let name = asset.get("name").and_then(serde_json::Value::as_str);
            let api_url = asset
                .get("apiUrl")
                .or_else(|| asset.get("url"))
                .and_then(serde_json::Value::as_str)
                .filter(|u| u.contains("/releases/assets/"));
            if let (Some(n), Some(u)) = (name, api_url) {
                map.insert(n.to_owned(), u.to_owned());
            }
        }
    }
    let accept = (!map.is_empty()).then(|| "application/octet-stream".to_owned());
    Ok((map, accept))
}

fn load_signing_key(args: &[String]) -> Result<String, String> {
    if let Some(path) = flag(args, "--key-file") {
        return fs::read_to_string(&path)
            .map(|s| s.trim().to_owned())
            .map_err(|err| format!("read {path}: {err}"));
    }
    env::var("NACHO_REPO_SIGNING_KEY")
        .map(|s| s.trim().to_owned())
        .map_err(|_| "set --key-file or NACHO_REPO_SIGNING_KEY".to_owned())
}

fn flag(args: &[String], name: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            return iter.next().cloned();
        }
    }
    None
}

fn iso_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

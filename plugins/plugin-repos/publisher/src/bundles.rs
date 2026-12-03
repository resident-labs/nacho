use std::collections::BTreeSet;
use std::fs;

use serde::Deserialize;

use crate::crypto::{RepoBundleEntry, RepoPluginEntry};

#[derive(Deserialize)]
#[serde(untagged)]
enum BundlesFile {
    List(Vec<RepoBundleEntry>),
    Wrapped { bundles: Vec<RepoBundleEntry> },
}

pub fn load_bundles(path: &str, plugins: &[RepoPluginEntry]) -> Result<Vec<RepoBundleEntry>, String> {
    let raw = fs::read_to_string(path).map_err(|err| format!("read {path}: {err}"))?;
    parse_and_validate(&raw, plugins)
}

pub fn parse_and_validate(
    raw: &str,
    plugins: &[RepoPluginEntry],
) -> Result<Vec<RepoBundleEntry>, String> {
    let parsed: BundlesFile =
        serde_json::from_str(raw).map_err(|err| format!("parse bundles: {err}"))?;
    let bundles = match parsed {
        BundlesFile::List(list) => list,
        BundlesFile::Wrapped { bundles } => bundles,
    };
    let known: BTreeSet<&str> = plugins.iter().map(|p| p.id.as_str()).collect();
    let mut seen_ids = BTreeSet::new();
    for bundle in &bundles {
        validate_bundle(bundle, &known, &mut seen_ids)?;
    }
    Ok(bundles)
}

fn validate_bundle<'a>(
    bundle: &'a RepoBundleEntry,
    known_plugins: &BTreeSet<&str>,
    seen_ids: &mut BTreeSet<&'a str>,
) -> Result<(), String> {
    if bundle.id.trim().is_empty() {
        return Err("bundle id must not be empty".to_owned());
    }
    if bundle.name.trim().is_empty() {
        return Err(format!("bundle {} name must not be empty", bundle.id));
    }
    if bundle.version.trim().is_empty() {
        return Err(format!("bundle {} version must not be empty", bundle.id));
    }
    if !seen_ids.insert(bundle.id.as_str()) {
        return Err(format!("duplicate bundle id {}", bundle.id));
    }
    if bundle.plugins.is_empty() {
        return Err(format!("bundle {} must list at least one plugin", bundle.id));
    }
    let mut seen_members = BTreeSet::new();
    for plugin_id in &bundle.plugins {
        if !seen_members.insert(plugin_id.as_str()) {
            return Err(format!(
                "bundle {} lists duplicate plugin {plugin_id}",
                bundle.id
            ));
        }
        if !known_plugins.contains(plugin_id.as_str()) {
            return Err(format!(
                "bundle {} references unknown plugin {plugin_id}",
                bundle.id
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plugin(id: &str) -> RepoPluginEntry {
        RepoPluginEntry {
            id: id.to_owned(),
            name: id.to_owned(),
            version: "0.1.0".to_owned(),
            summary: String::new(),
            category: "tools".to_owned(),
            provides: vec![],
            requires: vec![],
            min_contracts_version: "0.1.0".to_owned(),
            wasm_url: "https://example.test/p.wasm".to_owned(),
            auth_wasm_url: None,
            auth_accept: None,
            sha256: "00".to_owned(),
            size_bytes: 1,
            source_url: String::new(),
        }
    }

    #[test]
    fn validates_bundles_list_and_wrapped_object() {
        let plugins = vec![sample_plugin("acme.a"), sample_plugin("acme.b")];
        let list = r#"[{"id":"acme.kit","name":"Kit","version":"1.0.0","plugins":["acme.a","acme.b"]}]"#;
        let parsed = parse_and_validate(list, &plugins).expect("list");
        assert_eq!(parsed.len(), 1);
        let wrapped = format!(r#"{{"bundles":{list}}}"#);
        let parsed_wrapped = parse_and_validate(&wrapped, &plugins).expect("wrapped");
        assert_eq!(parsed_wrapped, parsed);
    }

    #[test]
    fn rejects_unknown_members_duplicates_and_empty_plugins() {
        let plugins = vec![sample_plugin("acme.a")];
        let unknown = r#"[{"id":"b","name":"B","version":"1.0.0","plugins":["acme.missing"]}]"#;
        assert!(parse_and_validate(unknown, &plugins).is_err());

        let dup_member = r#"[{"id":"b","name":"B","version":"1.0.0","plugins":["acme.a","acme.a"]}]"#;
        assert!(parse_and_validate(dup_member, &plugins).is_err());

        let dup_id = r#"[
            {"id":"b","name":"B","version":"1.0.0","plugins":["acme.a"]},
            {"id":"b","name":"B2","version":"1.0.0","plugins":["acme.a"]}
        ]"#;
        assert!(parse_and_validate(dup_id, &plugins).is_err());

        let empty = r#"[{"id":"b","name":"B","version":"1.0.0","plugins":[]}]"#;
        assert!(parse_and_validate(empty, &plugins).is_err());
    }
}

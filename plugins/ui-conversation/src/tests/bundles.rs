#![allow(clippy::unwrap_used)]

use serde_json::json;

use super::{FakeHost, action, block_on};

fn seed_repo_with_bundles(host: &FakeHost) {
    *host.plugin_repos.lock().unwrap() = json!({
        "sources": [{
            "id": "nacho-official",
            "name": "Nacho Official",
            "owner": "Ola Hulleberg",
            "url": "https://repo.example.com",
            "enabled": true,
            "plugin_count": 2,
            "bundle_count": 1
        }],
        "catalog": [{
            "id": "acme.alpha",
            "name": "Alpha",
            "version": "1.0.0",
            "summary": "Alpha plugin",
            "category": "tools",
            "min_contracts_version": "0.1.0",
            "size_bytes": 4096,
            "repo_id": "nacho-official",
            "repo_name": "Nacho Official",
            "repo_owner": "Ola Hulleberg",
            "status": "available",
            "persisted_wasm": false
        }],
        "bundles": [{
            "id": "acme.starter",
            "name": "Starter Kit",
            "version": "1.0.0",
            "summary": "Essential tools bundle",
            "category": "tools",
            "plugins": ["acme.alpha", "acme.beta"],
            "total_size_bytes": 8192,
            "repo_id": "nacho-official",
            "repo_name": "Nacho Official",
            "repo_owner": "Ola Hulleberg",
            "installed_count": 0,
            "status": "available"
        }],
        "auto_update": false,
        "contracts_version": "0.1.0",
        "updates_available": 0
    });
}

#[test]
fn browse_renders_bundles_and_bundles_category_omits_individual_plugins() {
    let host = FakeHost::default();
    seed_repo_with_bundles(&host);
    assert!(action(&host, "set_plugin_tab", json!({ "tab": "browse" })).ok);

    let studio = crate::state::StudioState::default();
    let all_view = block_on(crate::plugins_page::page(&host, &studio));
    let all_json = serde_json::to_string(&all_view).unwrap();
    assert!(all_json.contains("Starter Kit"));
    assert!(all_json.contains("Install bundle"));
    assert!(all_json.contains("Alpha plugin"));
    assert!(all_json.contains("plugins-cat-bundles"));

    assert!(action(&host, "set_plugin_category", json!({ "category": "bundles" })).ok);
    let bundles_only = block_on(crate::plugins_page::page(&host, &studio));
    let bundles_json = serde_json::to_string(&bundles_only).unwrap();
    assert!(bundles_json.contains("Starter Kit"));
    assert!(!bundles_json.contains("Alpha plugin"));
    assert!(!bundles_json.contains("No plugins match"));
}

#[test]
fn bundle_actions_delegate_to_plugin_repos_service() {
    let host = FakeHost::default();
    let installed = action(
        &host,
        "install_repo_bundle",
        json!({ "bundle_id": "acme.starter", "repo_id": "nacho-official" }),
    );
    assert!(installed.ok);
    let removed = action(
        &host,
        "remove_repo_bundle",
        json!({ "bundle_id": "acme.starter" }),
    );
    assert!(removed.ok);
    let calls = host.calls.lock().unwrap().clone();
    assert!(calls.contains(&"service.plugin_repos.install_bundle".to_owned()));
    assert!(calls.contains(&"service.plugin_repos.remove_bundle".to_owned()));
}

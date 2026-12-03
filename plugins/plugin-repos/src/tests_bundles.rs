use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;

use crate::api;
use crate::crypto;
use crate::manifest::SERVICE;
use crate::model::{
    CatalogStatus, RepoBundleEntry, RepoIndexPayload, RepoMeta, RepoPluginEntry, SignedRepoIndex,
};
use crate::tests::{FakeHost, block_on, dispatch_state, plugin_entry};

fn sign_bundle_index(
    seed: [u8; 32],
    repo_url: &str,
    plugins: Vec<RepoPluginEntry>,
    bundles: Vec<RepoBundleEntry>,
) -> String {
    let key = SigningKey::from_bytes(&seed);
    let pub_bytes = key.verifying_key().to_bytes();
    let payload = RepoIndexPayload {
        format_version: 1,
        repo: RepoMeta {
            name: "Bundle Repo".to_owned(),
            owner: "Maintainers".to_owned(),
            description: "Signed repo with bundles".to_owned(),
            url: repo_url.to_owned(),
            public_key: crypto::encode_hex(&pub_bytes),
            auth: None,
        },
        generated_at: "1796000000".to_owned(),
        plugins,
        bundles,
    };
    let canonical = serde_json::to_vec(&payload).expect("canonical");
    let sig = key.sign(&canonical);
    let signed = SignedRepoIndex {
        format_version: payload.format_version,
        repo: payload.repo,
        generated_at: payload.generated_at,
        plugins: payload.plugins,
        bundles: payload.bundles,
        signature: crypto::encode_hex(&sig.to_bytes()),
    };
    serde_json::to_string(&signed).expect("json")
}

fn bundle_entry(id: &str, version: &str, plugins: &[&str]) -> RepoBundleEntry {
    RepoBundleEntry {
        id: id.to_owned(),
        name: format!("Bundle {id}"),
        version: version.to_owned(),
        summary: format!("Curated bundle {id}"),
        category: "tools".to_owned(),
        plugins: plugins.iter().map(|s| (*s).to_owned()).collect(),
        source_url: "https://github.com/example/bundles".to_owned(),
    }
}

#[test]
fn signed_index_signs_bundles_and_rejects_bundle_tampering() {
    let host = FakeHost::default();
    let wasm = b"\0asm\x01\0\0\0alpha";
    let p_a = plugin_entry("acme.alpha", "1.0.0", "0.1.0", wasm);
    let b1 = bundle_entry("acme.starter", "1.0.0", &["acme.alpha"]);
    let valid = sign_bundle_index([21u8; 32], "https://bundles.example.test", vec![p_a], vec![b1]);
    assert!(valid.contains("\"bundles\""));
    let tampered = valid.replace("Curated bundle acme.starter", "Evil bundle");
    host.set_http("https://evil.example.test/index.json", 200, tampered);
    assert!(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "add_repo",
            json!({ "url": "https://evil.example.test" }),
        ))
        .is_err()
    );
    host.set_http("https://bundles.example.test/index.json", 200, valid);
    let state = dispatch_state(
        &host,
        "add_repo",
        json!({ "url": "https://bundles.example.test" }),
    );
    let src = state
        .sources
        .iter()
        .find(|s| s.url == "https://bundles.example.test")
        .expect("source");
    assert_eq!(src.bundle_count, 1);
    assert_eq!(state.bundles.len(), 1);
    assert_eq!(state.bundles[0].status, CatalogStatus::Available);
}

#[test]
fn install_bundle_enforces_strict_same_repo_members() {
    let host = FakeHost::default();
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", b"\0asm\x01\0\0\0mod-a");
    let p_b = plugin_entry("acme.b", "1.0.0", "0.1.0", b"\0asm\x01\0\0\0mod-b");
    let other_idx = sign_bundle_index([22u8; 32], "https://other.example.test", vec![p_b], vec![]);
    let strict_idx = sign_bundle_index(
        [23u8; 32],
        "https://strict.example.test",
        vec![p_a],
        vec![bundle_entry("acme.cross", "1.0.0", &["acme.a", "acme.b"])],
    );
    host.set_http("https://other.example.test/index.json", 200, other_idx);
    host.set_http("https://strict.example.test/index.json", 200, strict_idx);
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://other.example.test" }));
    let state = dispatch_state(&host, "add_repo", json!({ "url": "https://strict.example.test" }));
    assert_eq!(state.bundles[0].status, CatalogStatus::Incompatible);
    let res = block_on(api::dispatch(&host, SERVICE, "install_bundle", json!({ "bundle_id": "acme.cross" })));
    assert!(res.is_err());
    assert!(host.loaded.lock().expect("loaded").is_empty());
}

#[test]
fn install_bundle_verifies_all_member_hashes_before_loading_any() {
    let host = FakeHost::default();
    let wasm_a = b"\0asm\x01\0\0\0mod-a";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm_a);
    let p_b = plugin_entry("acme.b", "1.0.0", "0.1.0", b"\0asm\x01\0\0\0mod-b");
    let atomic_idx = sign_bundle_index(
        [24u8; 32],
        "https://atomic.example.test",
        vec![p_a.clone(), p_b.clone()],
        vec![bundle_entry("acme.atomic", "1.0.0", &["acme.a", "acme.b"])],
    );
    host.set_http("https://atomic.example.test/index.json", 200, atomic_idx);
    host.set_http(&p_a.wasm_url, 200, STANDARD.encode(wasm_a));
    host.set_http(&p_b.wasm_url, 200, STANDARD.encode(b"corrupted-b"));
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://atomic.example.test" }));
    let res = block_on(api::dispatch(&host, SERVICE, "install_bundle", json!({ "bundle_id": "acme.atomic" })));
    assert!(res.is_err());
    assert!(host.loaded.lock().expect("loaded").is_empty());
}

#[test]
fn install_and_remove_bundle_preserves_shared_members_and_skips_self_unload() {
    let host = FakeHost::default();
    let wasm_a = b"\0asm\x01\0\0\0mod-a";
    let wasm_b = b"\0asm\x01\0\0\0mod-b";
    let wasm_self = b"\0asm\x01\0\0\0self-repos";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm_a);
    let p_b = plugin_entry("acme.b", "1.0.0", "0.1.0", wasm_b);
    let p_self = plugin_entry("nacho.plugin-repos", "0.2.0", "0.1.0", wasm_self);
    let b1 = bundle_entry("acme.one", "1.0.0", &["nacho.plugin-repos", "acme.a", "acme.b"]);
    let b2 = bundle_entry("acme.two", "1.0.0", &["acme.b"]);
    let idx = sign_bundle_index(
        [25u8; 32],
        "https://suite.example.test",
        vec![p_a.clone(), p_b.clone(), p_self.clone()],
        vec![b1, b2],
    );
    host.set_http("https://suite.example.test/index.json", 200, idx);
    host.set_http(&p_a.wasm_url, 200, STANDARD.encode(wasm_a));
    host.set_http(&p_b.wasm_url, 200, STANDARD.encode(wasm_b));
    host.set_http(&p_self.wasm_url, 200, STANDARD.encode(wasm_self));
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://suite.example.test" }));

    let after_one = dispatch_state(
        &host,
        "install_bundle",
        json!({ "bundle_id": "acme.one" }),
    );
    assert_eq!(host.loaded.lock().expect("loaded").len(), 2);
    assert_eq!(
        host.scheduled.lock().expect("scheduled").as_slice(),
        &["nacho.plugin-repos"]
    );
    assert_eq!(
        after_one
            .bundles
            .iter()
            .find(|b| b.id == "acme.one")
            .expect("b1")
            .status,
        CatalogStatus::Installed
    );

    let _ = dispatch_state(&host, "install_bundle", json!({ "bundle_id": "acme.two" }));
    let after_remove = dispatch_state(
        &host,
        "remove_bundle",
        json!({ "bundle_id": "acme.one" }),
    );
    assert_eq!(
        host.unloaded.lock().expect("unloaded").as_slice(),
        &["acme.a"]
    );
    assert_eq!(
        after_remove
            .bundles
            .iter()
            .find(|b| b.id == "acme.two")
            .expect("b2")
            .status,
        CatalogStatus::Installed
    );
}

#[test]
fn bundle_update_does_not_reinstall_manually_unloaded_member_but_installs_new_members() {
    let host = FakeHost::default();
    let wasm_a = b"\0asm\x01\0\0\0mod-a";
    let wasm_b = b"\0asm\x01\0\0\0mod-b";
    let wasm_c = b"\0asm\x01\0\0\0mod-c";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm_a);
    let p_b = plugin_entry("acme.b", "1.0.0", "0.1.0", wasm_b);
    let p_c = plugin_entry("acme.c", "1.0.0", "0.1.0", wasm_c);
    let v1 = sign_bundle_index(
        [26u8; 32],
        "https://evo.example.test",
        vec![p_a.clone(), p_b.clone()],
        vec![bundle_entry("acme.pack", "1.0.0", &["acme.a", "acme.b"])],
    );
    host.set_http("https://evo.example.test/index.json", 200, v1);
    host.set_http(&p_a.wasm_url, 200, STANDARD.encode(wasm_a));
    host.set_http(&p_b.wasm_url, 200, STANDARD.encode(wasm_b));
    host.set_http(&p_c.wasm_url, 200, STANDARD.encode(wasm_c));
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://evo.example.test" }));
    let _ = dispatch_state(&host, "install_bundle", json!({ "bundle_id": "acme.pack" }));

    let _ = dispatch_state(&host, "revert_plugin", json!({ "plugin_id": "acme.b" }));
    let after_manual = dispatch_state(&host, "get_state", json!(null));
    assert_eq!(after_manual.bundles[0].status, CatalogStatus::Available);
    assert_eq!(after_manual.updates_available, 0);

    let loaded_before = host.loaded.lock().expect("loaded").len();
    let _ = dispatch_state(&host, "update_all", json!(null));
    assert_eq!(host.loaded.lock().expect("loaded").len(), loaded_before);

    let v2 = sign_bundle_index(
        [26u8; 32],
        "https://evo.example.test",
        vec![p_a, p_b, p_c],
        vec![bundle_entry("acme.pack", "1.1.0", &["acme.a", "acme.b", "acme.c"])],
    );
    host.set_http("https://evo.example.test/index.json", 200, v2);
    let synced = dispatch_state(&host, "refresh_repos", json!({}));
    assert_eq!(synced.updates_available, 1);
    assert_eq!(synced.bundles[0].status, CatalogStatus::UpdateAvailable);

    let updated = dispatch_state(&host, "update_all", json!(null));
    assert_eq!(updated.updates_available, 0);
    assert_eq!(updated.bundles[0].status, CatalogStatus::Installed);
}

#[test]
fn multi_repo_bundle_dedup_keeps_newer_semver_and_updates_bundle_count_on_sync() {
    let host = FakeHost::default();
    let wasm = b"\0asm\x01\0\0\0shared";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm);
    let old_idx = sign_bundle_index(
        [27u8; 32],
        "https://old.example.test",
        vec![p_a.clone()],
        vec![bundle_entry("acme.shared", "1.0.0", &["acme.a"])],
    );
    let new_idx = sign_bundle_index(
        [28u8; 32],
        "https://new.example.test",
        vec![p_a.clone()],
        vec![bundle_entry("acme.shared", "2.0.0", &["acme.a"])],
    );
    host.set_http("https://old.example.test/index.json", 200, old_idx);
    host.set_http("https://new.example.test/index.json", 200, new_idx);
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://old.example.test" }));
    let state = dispatch_state(&host, "add_repo", json!({ "url": "https://new.example.test" }));
    assert_eq!(state.bundles.len(), 1);
    assert_eq!(state.bundles[0].version, "2.0.0");

    let empty_bundles_idx = sign_bundle_index([28u8; 32], "https://new.example.test", vec![p_a], vec![]);
    host.set_http("https://new.example.test/index.json", 200, empty_bundles_idx);
    let synced = dispatch_state(&host, "refresh_repos", json!({}));
    let new_src = synced
        .sources
        .iter()
        .find(|s| s.url == "https://new.example.test")
        .expect("new src");
    assert_eq!(new_src.bundle_count, 0);
}

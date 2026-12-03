use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, Signer, SigningKey};
use serde::Deserialize;
use serde_json::json;

use crate::api;
use crate::crypto;
use crate::manifest::SERVICE;
use crate::model::{
    CatalogStatus, RepoBundleEntry, RepoBundlesPayload, RepoIndexPayload, RepoMeta,
    RepoPluginEntry, SignedRepoIndex,
};
use crate::tests::{FakeHost, block_on, dispatch_state, plugin_entry};

fn sign_bundle_index(
    seed: [u8; 32],
    repo_url: &str,
    plugins: Vec<RepoPluginEntry>,
    bundles: Vec<RepoBundleEntry>,
) -> String {
    let key = SigningKey::from_bytes(&seed);
    let pub_hex = crypto::encode_hex(key.verifying_key().as_bytes());
    let payload = RepoIndexPayload {
        format_version: 1,
        repo: RepoMeta {
            name: "Bundle Repo".to_owned(),
            owner: "Maintainers".to_owned(),
            description: "Signed repo with bundles".to_owned(),
            url: repo_url.to_owned(),
            public_key: pub_hex.clone(),
            auth: None,
        },
        generated_at: "1796000000".to_owned(),
        plugins,
    };
    let canonical = serde_json::to_vec(&payload).expect("canonical");
    let sig = key.sign(&canonical);
    let bundles_signature = if bundles.is_empty() {
        None
    } else {
        let bundles_payload = RepoBundlesPayload {
            format_version: payload.format_version,
            repo_url: payload.repo.url.clone(),
            public_key: pub_hex,
            generated_at: payload.generated_at.clone(),
            bundles: bundles.clone(),
        };
        let bundles_canonical = serde_json::to_vec(&bundles_payload).expect("bundles canonical");
        Some(crypto::encode_hex(&key.sign(&bundles_canonical).to_bytes()))
    };
    let signed = SignedRepoIndex {
        format_version: payload.format_version,
        repo: payload.repo,
        generated_at: payload.generated_at,
        plugins: payload.plugins,
        bundles,
        signature: crypto::encode_hex(&sig.to_bytes()),
        bundles_signature,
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

#[derive(Deserialize)]
struct PrePrSignedIndex {
    format_version: u32,
    repo: RepoMeta,
    generated_at: String,
    #[serde(default)]
    plugins: Vec<RepoPluginEntry>,
    signature: String,
}

#[test]
fn index_with_bundles_verifies_under_pre_pr_payload_and_rejects_bundle_tampering() {
    let host = FakeHost::default();
    let seed = [21u8; 32];
    let key = SigningKey::from_bytes(&seed);
    let p_a = plugin_entry("acme.alpha", "1.0.0", "0.1.0", b"\0asm\x01\0\0\0alpha");
    let b1 = bundle_entry("acme.starter", "1.0.0", &["acme.alpha"]);
    let valid = sign_bundle_index(seed, "https://bundles.example.test", vec![p_a], vec![b1]);
    assert!(valid.contains("\"bundles\""));
    assert!(valid.contains("\"bundles_signature\""));

    let legacy: PrePrSignedIndex = serde_json::from_str(&valid).expect("pre-pr decode");
    let legacy_payload = RepoIndexPayload {
        format_version: legacy.format_version,
        repo: legacy.repo,
        generated_at: legacy.generated_at,
        plugins: legacy.plugins,
    };
    let legacy_bytes = serde_json::to_vec(&legacy_payload).expect("legacy bytes");
    let sig_arr: [u8; 64] = crypto::decode_hex(&legacy.signature)
        .expect("hex")
        .try_into()
        .expect("64 bytes");
    key.verifying_key()
        .verify_strict(&legacy_bytes, &Signature::from_bytes(&sig_arr))
        .expect("pre-pr client verifies plugins signature");

    let tampered = valid.replace("Curated bundle acme.starter", "Evil bundle");
    host.set_http("https://evil.example.test/index.json", 200, tampered);
    assert!(
        block_on(api::dispatch(&host, SERVICE, "add_repo", json!({ "url": "https://evil.example.test" })))
            .is_err()
    );

    let mut stripped: SignedRepoIndex = serde_json::from_str(&valid).expect("parse");
    stripped.bundles_signature = None;
    host.set_http(
        "https://unsigned.example.test/index.json",
        200,
        serde_json::to_string(&stripped).expect("json"),
    );
    assert!(
        block_on(api::dispatch(&host, SERVICE, "add_repo", json!({ "url": "https://unsigned.example.test" })))
            .is_err()
    );

    host.set_http("https://bundles.example.test/index.json", 200, valid);
    let state = dispatch_state(&host, "add_repo", json!({ "url": "https://bundles.example.test" }));
    let src = state.sources.iter().find(|s| s.url == "https://bundles.example.test").expect("src");
    assert_eq!(src.bundle_count, 1);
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
fn mid_bundle_load_failure_persists_already_loaded_members_without_bundle_record() {
    let host = FakeHost::default();
    let wasm_a = b"\0asm\x01\0\0\0mod-a";
    let wasm_b = b"\0asm\x01\0\0\0mod-b";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm_a);
    let p_b = plugin_entry("acme.b", "1.0.0", "0.1.0", wasm_b);
    let idx = sign_bundle_index(
        [29u8; 32],
        "https://midfail.example.test",
        vec![p_a.clone(), p_b.clone()],
        vec![bundle_entry("acme.pair", "1.0.0", &["acme.a", "acme.b"])],
    );
    host.set_http("https://midfail.example.test/index.json", 200, idx);
    host.set_http(&p_a.wasm_url, 200, STANDARD.encode(wasm_a));
    host.set_http(&p_b.wasm_url, 200, STANDARD.encode(wasm_b));
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://midfail.example.test" }));
    *host.fail_load_on_call.lock().expect("fail") = Some(2);

    assert!(
        block_on(api::dispatch(&host, SERVICE, "install_bundle", json!({ "bundle_id": "acme.pair" })))
            .is_err()
    );
    let state = dispatch_state(&host, "get_state", json!(null));
    assert_eq!(
        state.catalog.iter().find(|p| p.id == "acme.a").expect("a").status,
        CatalogStatus::Installed
    );
    assert_eq!(
        state.catalog.iter().find(|p| p.id == "acme.b").expect("b").status,
        CatalogStatus::Available
    );
    assert!(state.bundles[0].installed_version.is_none());
}

#[test]
fn install_and_remove_bundle_preserves_shared_preexisting_and_self_members() {
    let host = FakeHost::default();
    let wasm_a = b"\0asm\x01\0\0\0mod-a";
    let wasm_b = b"\0asm\x01\0\0\0mod-b";
    let wasm_pre = b"\0asm\x01\0\0\0mod-pre";
    let wasm_self = b"\0asm\x01\0\0\0self-repos";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm_a);
    let p_b = plugin_entry("acme.b", "1.0.0", "0.1.0", wasm_b);
    let p_pre = plugin_entry("acme.pre", "1.0.0", "0.1.0", wasm_pre);
    let p_self = plugin_entry("nacho.plugin-repos", "0.2.0", "0.1.0", wasm_self);
    let b1 = bundle_entry("acme.one", "1.0.0", &["nacho.plugin-repos", "acme.pre", "acme.a", "acme.b"]);
    let b2 = bundle_entry("acme.two", "1.0.0", &["acme.b"]);
    let idx = sign_bundle_index(
        [25u8; 32],
        "https://suite.example.test",
        vec![p_a.clone(), p_b.clone(), p_pre.clone(), p_self.clone()],
        vec![b1, b2],
    );
    host.set_http("https://suite.example.test/index.json", 200, idx);
    host.set_http(&p_a.wasm_url, 200, STANDARD.encode(wasm_a));
    host.set_http(&p_b.wasm_url, 200, STANDARD.encode(wasm_b));
    host.set_http(&p_pre.wasm_url, 200, STANDARD.encode(wasm_pre));
    host.set_http(&p_self.wasm_url, 200, STANDARD.encode(wasm_self));
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://suite.example.test" }));
    let _ = dispatch_state(&host, "install_plugin", json!({ "plugin_id": "acme.pre" }));

    let after_one = dispatch_state(&host, "install_bundle", json!({ "bundle_id": "acme.one" }));
    assert_eq!(host.scheduled.lock().expect("scheduled").as_slice(), &["nacho.plugin-repos"]);
    assert_eq!(after_one.bundles[0].status, CatalogStatus::Installed);

    let _ = dispatch_state(&host, "install_bundle", json!({ "bundle_id": "acme.two" }));
    host.set_kernel_status(json!({
        "contracts_version": "0.1.0",
        "plugins": [
            { "id": "nacho.plugin-repos", "version": "0.2.0" },
            { "id": "acme.pre", "version": "1.0.0" },
            { "id": "acme.a", "version": "1.0.0" },
            { "id": "acme.b", "version": "1.0.0" }
        ]
    }));
    let after_remove = dispatch_state(&host, "remove_bundle", json!({ "bundle_id": "acme.one" }));
    assert_eq!(host.unloaded.lock().expect("unloaded").as_slice(), &["acme.a"]);
    assert_eq!(
        after_remove.bundles.iter().find(|b| b.id == "acme.two").expect("b2").status,
        CatalogStatus::Installed
    );
}

#[test]
fn remove_bundle_rejects_uninstalled_and_preserves_record_on_unload_error() {
    let host = FakeHost::default();
    let wasm_a = b"\0asm\x01\0\0\0mod-a";
    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", wasm_a);
    let idx = sign_bundle_index(
        [30u8; 32],
        "https://rm.example.test",
        vec![p_a.clone()],
        vec![bundle_entry("acme.only", "1.0.0", &["acme.a"])],
    );
    host.set_http("https://rm.example.test/index.json", 200, idx);
    host.set_http(&p_a.wasm_url, 200, STANDARD.encode(wasm_a));
    let _ = dispatch_state(&host, "add_repo", json!({ "url": "https://rm.example.test" }));
    let _ = dispatch_state(&host, "install_plugin", json!({ "plugin_id": "acme.a" }));

    let err = block_on(api::dispatch(&host, SERVICE, "remove_bundle", json!({ "bundle_id": "acme.only" })))
        .expect_err("never-installed bundle must fail");
    assert_eq!(err.code, "bundle_not_installed");
    assert!(host.unloaded.lock().expect("unloaded").is_empty());

    let _ = dispatch_state(&host, "revert_plugin", json!({ "plugin_id": "acme.a" }));
    let _ = dispatch_state(&host, "install_bundle", json!({ "bundle_id": "acme.only" }));
    host.set_kernel_status(json!({
        "contracts_version": "0.1.0",
        "plugins": [{ "id": "acme.a", "version": "1.0.0" }]
    }));
    host.fail_unload_ids.lock().expect("fail").push("acme.a".to_owned());
    assert!(
        block_on(api::dispatch(&host, SERVICE, "remove_bundle", json!({ "bundle_id": "acme.only" })))
            .is_err()
    );
    let after_fail = dispatch_state(&host, "get_state", json!(null));
    assert_eq!(after_fail.bundles[0].status, CatalogStatus::Installed);
    assert_eq!(after_fail.bundles[0].installed_version.as_deref(), Some("1.0.0"));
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
fn multi_repo_bundle_dedup_and_legacy_repo_source_kv_compat() {
    let host = FakeHost::default();
    host.store.lock().expect("store").insert(
        ("plugin_repos".to_owned(), "sources".to_owned()),
        json!([{
            "id": "legacy-repo",
            "name": "Legacy",
            "owner": "Old",
            "description": "Stored before bundles",
            "url": "https://legacy.example.test",
            "enabled": true,
            "public_key": "",
            "fingerprint": "",
            "last_synced_at": null,
            "last_error": null,
            "plugin_count": 3,
            "auth": null,
            "auth_state": { "state": "none" }
        }]),
    );
    let legacy_state = dispatch_state(&host, "get_state", json!(null));
    assert_eq!(legacy_state.sources[0].bundle_count, 0);

    let p_a = plugin_entry("acme.a", "1.0.0", "0.1.0", b"\0asm\x01\0\0\0shared");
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

    let empty_idx = sign_bundle_index([28u8; 32], "https://new.example.test", vec![p_a], vec![]);
    host.set_http("https://new.example.test/index.json", 200, empty_idx);
    let synced = dispatch_state(&host, "refresh_repos", json!({}));
    let new_src = synced.sources.iter().find(|s| s.url == "https://new.example.test").expect("src");
    assert_eq!(new_src.bundle_count, 0);
}

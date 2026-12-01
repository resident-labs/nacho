use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::file_store::{
    AttachmentMeta, AttachmentRef, DeleteFileReq, GetMetaReq, ImportPathReq, PutFileReq,
    ResolveForSessionReq, ResolveForSessionRes, ResolveLocalReq,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::FileStoreLocalNativePlugin;

struct MemoryStorage {
    entries: Mutex<HashMap<(String, String), Value>>,
}

impl MemoryStorage {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl PluginInstance for MemoryStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::STORAGE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let mut map = self.entries.lock().unwrap();
            match method {
                "kv_put" => {
                    let req: KvPutReq = input.parse_json()?;
                    map.insert((req.namespace, req.key), req.value);
                    Payload::json(&serde_json::json!({ "ok": true }))
                }
                "kv_get" => {
                    let req: KvGetReq = input.parse_json()?;
                    let value = map.get(&(req.namespace, req.key)).cloned();
                    Payload::json(&KvGetRes { value })
                }
                "kv_delete" => {
                    let req: KvDeleteReq = input.parse_json()?;
                    map.remove(&(req.namespace, req.key));
                    Payload::json(&serde_json::json!({ "ok": true }))
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

struct TestEnv {
    kernel: Kernel,
    base_dir: PathBuf,
    root_dir: PathBuf,
    staging_dir: PathBuf,
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base_dir);
    }
}

async fn setup_env(label: &str) -> TestEnv {
    let mut rand = [0_u8; 8];
    getrandom::fill(&mut rand).unwrap();
    let suffix: String = rand.iter().map(|b| format!("{b:02x}")).collect();
    let base_dir = std::env::temp_dir().join(format!("nacho-fsl-{label}-{suffix}"));
    let root_dir = base_dir.join("files");
    let staging_dir = base_dir.join("staging");
    fs::create_dir_all(&root_dir).unwrap();
    fs::create_dir_all(&staging_dir).unwrap();
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(MemoryStorage::new()), Payload::empty())
        .await
        .unwrap();
    let plugin = FileStoreLocalNativePlugin::new(&root_dir, &staging_dir);
    kernel
        .register_plugin(Arc::new(plugin), Payload::empty())
        .await
        .unwrap();
    TestEnv {
        kernel,
        base_dir,
        root_dir,
        staging_dir,
    }
}

fn is_valid_att_id(id: &str) -> bool {
    let Some(hex) = id.strip_prefix("att_") else {
        return false;
    };
    hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn put_bytes(env: &TestEnv, scope_id: &str, name: &str, data: &[u8]) -> AttachmentRef {
    let req = PutFileReq {
        scope_id: scope_id.to_owned(),
        name: name.to_owned(),
        mime_type: "text/plain".to_owned(),
        bytes_base64: Some(STANDARD.encode(data)),
        staged_name: None,
    };
    env.kernel
        .call_service(services::FILE_STORE, "put", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

#[tokio::test]
async fn put_base64_resolve_and_delete_roundtrip() {
    let env = setup_env("roundtrip").await;
    let att = put_bytes(&env, "scope_1", "hello.txt", b"hello world").await;
    assert!(is_valid_att_id(&att.id));
    assert_eq!(att.name, "hello.txt");
    assert_eq!(att.size_bytes, 11);

    let meta: AttachmentMeta = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "get_meta",
            Payload::json(&GetMetaReq { id: att.id.clone() }).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(meta.scope_id, "scope_1");

    let resolved: ResolveForSessionRes = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "resolve_for_session",
            Payload::json(&ResolveForSessionReq {
                id: att.id.clone(),
                session_id: "sess-1".to_owned(),
            })
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(resolved.session_path, resolved.host_path);
    assert_eq!(fs::read(&resolved.host_path).unwrap(), b"hello world");

    env.kernel
        .call_service(
            services::FILE_STORE,
            "delete",
            Payload::json(&DeleteFileReq { id: att.id.clone() }).unwrap(),
        )
        .await
        .unwrap();
    assert!(!PathBuf::from(&resolved.host_path).exists());
    let missing = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "get_meta",
            Payload::json(&GetMetaReq { id: att.id }).unwrap(),
        )
        .await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn put_staged_name_consumes_staged_file_and_rejects_escape() {
    let env = setup_env("staged").await;
    let staged_file = env.staging_dir.join("stage_abc.tmp");
    fs::write(&staged_file, b"staged payload").unwrap();
    let req = PutFileReq {
        scope_id: "scope-2".to_owned(),
        name: "../../nested/report.md".to_owned(),
        mime_type: "text/markdown".to_owned(),
        bytes_base64: None,
        staged_name: Some("stage_abc.tmp".to_owned()),
    };
    let att: AttachmentRef = env
        .kernel
        .call_service(services::FILE_STORE, "put", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(att.name, "report.md");
    assert_eq!(att.size_bytes, 14);
    assert!(!staged_file.exists());

    let outside = env.base_dir.join("secret.txt");
    fs::write(&outside, b"secret").unwrap();
    for bad_staged in ["../secret.txt", "/etc/passwd", "sub/file.tmp", "..", ""] {
        let bad_req = PutFileReq {
            scope_id: "scope-2".to_owned(),
            name: "x.txt".to_owned(),
            mime_type: "text/plain".to_owned(),
            bytes_base64: None,
            staged_name: Some(bad_staged.to_owned()),
        };
        let res = env
            .kernel
            .call_service(
                services::FILE_STORE,
                "put",
                Payload::json(&bad_req).unwrap(),
            )
            .await;
        assert!(res.is_err(), "expected rejection for {bad_staged}");
    }
}

#[tokio::test]
async fn import_path_copies_regular_file_and_rejects_bad_scope() {
    let env = setup_env("import").await;
    let src = env.base_dir.join("diagram.svg");
    fs::write(&src, b"<svg/>").unwrap();
    let req = ImportPathReq {
        session_id: "sess-1".to_owned(),
        scope_id: "scope_3".to_owned(),
        path: src.to_string_lossy().into_owned(),
    };
    let att: AttachmentRef = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "import_path",
            Payload::json(&req).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(att.name, "diagram.svg");
    assert_eq!(att.mime_type, "image/svg+xml");
    assert_eq!(att.size_bytes, 6);

    let bad_scope = ImportPathReq {
        session_id: "sess-1".to_owned(),
        scope_id: "../escape".to_owned(),
        path: src.to_string_lossy().into_owned(),
    };
    let rejected = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "import_path",
            Payload::json(&bad_scope).unwrap(),
        )
        .await;
    assert!(rejected.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn escaping_symlinks_are_rejected_in_staging_and_import() {
    use std::os::unix::fs::symlink;

    let env = setup_env("symlinks_in").await;
    let outside = env.base_dir.join("outside.txt");
    fs::write(&outside, b"top secret").unwrap();
    let staged_link = env.staging_dir.join("evil.tmp");
    symlink(&outside, &staged_link).unwrap();

    let staged_req = PutFileReq {
        scope_id: "scope_4".to_owned(),
        name: "a.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        bytes_base64: None,
        staged_name: Some("evil.tmp".to_owned()),
    };
    let staged_res = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "put",
            Payload::json(&staged_req).unwrap(),
        )
        .await;
    assert!(staged_res.is_err());

    let import_req = ImportPathReq {
        session_id: "sess-1".to_owned(),
        scope_id: "scope_4".to_owned(),
        path: staged_link.to_string_lossy().into_owned(),
    };
    let import_res = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "import_path",
            Payload::json(&import_req).unwrap(),
        )
        .await;
    assert!(import_res.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn escaping_symlink_in_store_is_rejected_on_resolve() {
    use std::os::unix::fs::symlink;

    let env = setup_env("symlinks_out").await;
    let outside = env.base_dir.join("outside.txt");
    fs::write(&outside, b"top secret").unwrap();
    let att = put_bytes(&env, "scope_4", "legit.txt", b"legit").await;
    let stored_path = env
        .root_dir
        .join("scope_4")
        .join(&att.id)
        .join("legit.txt");
    fs::remove_file(&stored_path).unwrap();
    symlink(&outside, &stored_path).unwrap();

    let resolved = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "resolve_local",
            Payload::json(&ResolveLocalReq { id: att.id }).unwrap(),
        )
        .await;
    assert!(resolved.is_err());
}

#[tokio::test]
async fn resolve_local_rejects_invalid_and_missing_ids() {
    let env = setup_env("bad_ids").await;
    for bad_id in ["", "../etc", "a/b", "att_123.txt", "has space"] {
        let res = env
            .kernel
            .call_service(
                services::FILE_STORE,
                "resolve_local",
                Payload::json(&ResolveLocalReq {
                    id: bad_id.to_owned(),
                })
                .unwrap(),
            )
            .await;
        assert!(res.is_err(), "expected rejection for {bad_id}");
    }
    let missing = env
        .kernel
        .call_service(
            services::FILE_STORE,
            "resolve_local",
            Payload::json(&ResolveLocalReq {
                id: "att_00000000000000000000000000000000".to_owned(),
            })
            .unwrap(),
        )
        .await;
    assert!(missing.is_err());
}

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use nacho_contracts::file_store::{
    AttachmentRef, MAX_FILE_BYTES, PutFileReq, ResolveLocalReq, ResolveLocalRes,
};
use nacho_contracts::services;
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSnapshot};
use nacho_kernel::{Kernel, Payload};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use crate::client::{ClientError, EndpointKind, FileUpload, NachoClient};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshSignal {
    Event(Instant),
    ActionFinished { snapshot_started: Instant },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    InProcess {
        db_path: Option<PathBuf>,
        safe_mode: bool,
    },
    Remote(EndpointKind),
}

pub fn default_db_path() -> Option<PathBuf> {
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local").join("share"))
        })?;
    let db_path = data_dir.join("nacho").join("nacho.sqlite");
    let parent = db_path.parent()?;
    std::fs::create_dir_all(parent).ok()?;
    Some(db_path)
}

pub fn parse_launch_args<I>(args: I) -> LaunchMode
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let mut selected: Option<LaunchMode> = None;
    let mut safe_mode = false;
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--remote" => {
                if let Some(url) = iter.next() {
                    selected = Some(LaunchMode::Remote(EndpointKind::from_input(&url)));
                }
            }
            "--db" => {
                if let Some(path) = iter.next() {
                    selected = Some(LaunchMode::InProcess {
                        db_path: Some(PathBuf::from(path)),
                        safe_mode,
                    });
                }
            }
            "--memory" => {
                selected = Some(LaunchMode::InProcess {
                    db_path: None,
                    safe_mode,
                });
            }
            "--safe-mode" => safe_mode = true,
            _ => {}
        }
    }
    match selected {
        Some(LaunchMode::InProcess { db_path, .. }) => LaunchMode::InProcess { db_path, safe_mode },
        Some(other) => other,
        None => LaunchMode::InProcess {
            db_path: default_db_path(),
            safe_mode,
        },
    }
}

pub enum UiTransport {
    InProcess {
        kernel: Kernel,
    },
    Remote {
        client: Arc<NachoClient>,
        endpoint: EndpointKind,
    },
}

impl UiTransport {
    pub async fn get_ui_snapshot(&self) -> Result<UiSnapshot, ClientError> {
        match self {
            Self::InProcess { kernel } => {
                let req = Payload::json(&serde_json::json!({ "include_surfaces": false }))
                    .unwrap_or_else(|_| Payload::empty());
                let payload = kernel
                    .call_service(services::UI, "get_snapshot", req)
                    .await
                    .map_err(|err| ClientError::Kernel(err.to_string()))?;
                payload
                    .parse_json::<UiSnapshot>()
                    .map_err(|err| ClientError::Decode(err.to_string()))
            }
            Self::Remote { client, endpoint } => client.get_ui_snapshot(endpoint).await,
        }
    }

    pub async fn dispatch_ui_action(&self, req: &UiActionReq) -> Result<UiActionRes, ClientError> {
        match self {
            Self::InProcess { kernel } => {
                let input =
                    Payload::json(req).map_err(|err| ClientError::Decode(err.to_string()))?;
                let payload = kernel
                    .call_service(services::UI, "dispatch_action", input)
                    .await
                    .map_err(|err| ClientError::Kernel(err.to_string()))?;
                payload
                    .parse_json::<UiActionRes>()
                    .map_err(|err| ClientError::Decode(err.to_string()))
            }
            Self::Remote { client, endpoint } => client.dispatch_ui_action(endpoint, req).await,
        }
    }

    pub async fn fetch_file_bytes(
        &self,
        url: &str,
        max_bytes: Option<usize>,
    ) -> Result<Vec<u8>, ClientError> {
        match self {
            Self::InProcess { kernel } => {
                let id = extract_file_id(url)
                    .ok_or_else(|| ClientError::Decode("invalid file url".to_owned()))?;
                let req = ResolveLocalReq { id: id.to_owned() };
                let input =
                    Payload::json(&req).map_err(|err| ClientError::Decode(err.to_string()))?;
                let payload = kernel
                    .call_service(services::FILE_STORE, "resolve_local", input)
                    .await
                    .map_err(|err| ClientError::Kernel(err.to_string()))?;
                let resolved: ResolveLocalRes = payload
                    .parse_json()
                    .map_err(|err| ClientError::Decode(err.to_string()))?;
                let mut bytes = tokio::fs::read(&resolved.host_path)
                    .await
                    .map_err(|err| ClientError::Network(err.to_string()))?;
                if let Some(limit) = max_bytes
                    && bytes.len() > limit
                {
                    bytes.truncate(limit);
                }
                Ok(bytes)
            }
            Self::Remote { client, endpoint } => {
                client.fetch_file_bytes(endpoint, url, max_bytes).await
            }
        }
    }

    pub async fn upload_file_path(
        &self,
        path: &Path,
        scope_id: &str,
        name: &str,
        mime_type: &str,
    ) -> Result<AttachmentRef, ClientError> {
        let bytes = read_file_bounded(path).await?;
        self.upload_file_bytes(FileUpload {
            scope_id,
            name,
            mime_type,
            bytes,
        })
        .await
    }

    pub async fn upload_file_bytes(
        &self,
        file: FileUpload<'_>,
    ) -> Result<AttachmentRef, ClientError> {
        match self {
            Self::InProcess { kernel } => {
                let req = PutFileReq {
                    scope_id: file.scope_id.to_owned(),
                    name: file.name.to_owned(),
                    mime_type: file.mime_type.to_owned(),
                    bytes_base64: Some(BASE64.encode(&file.bytes)),
                    staged_name: None,
                };
                let input =
                    Payload::json(&req).map_err(|err| ClientError::Decode(err.to_string()))?;
                let payload = kernel
                    .call_service(services::FILE_STORE, "put", input)
                    .await
                    .map_err(|err| ClientError::Kernel(err.to_string()))?;
                payload
                    .parse_json::<AttachmentRef>()
                    .map_err(|err| ClientError::Decode(err.to_string()))
            }
            Self::Remote { client, endpoint } => client.upload_file(endpoint, file).await,
        }
    }
}

async fn read_file_bounded(path: &Path) -> Result<Vec<u8>, ClientError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|err| ClientError::Network(err.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|err| ClientError::Network(err.to_string()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ClientError::Network("file exceeds maximum size".to_owned()));
    }
    Ok(bytes)
}

fn extract_file_id(url: &str) -> Option<&str> {
    let without_query = url.split('?').next()?;
    let trimmed = without_query.trim_start_matches('/');
    let rest = trimmed.strip_prefix("files/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest)
}

pub async fn boot_in_process(
    db_path: Option<PathBuf>,
    safe_mode: bool,
    notify_tx: mpsc::UnboundedSender<RefreshSignal>,
) -> Result<UiTransport, ClientError> {
    let (kernel, rpc) =
        nacho_host_local::boot_full_kernel_with_options(db_path.as_deref(), safe_mode)
            .await
            .map_err(|err| ClientError::Kernel(err.to_string()))?;
    let mut notifications = rpc.subscribe_notifications();
    tokio::spawn(async move {
        loop {
            match notifications.recv().await {
                Ok(_) => {
                    if notify_tx
                        .send(RefreshSignal::Event(Instant::now()))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    });
    Ok(UiTransport::InProcess { kernel })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_launch_modes() {
        assert_eq!(
            parse_launch_args(["--memory".to_owned()]),
            LaunchMode::InProcess {
                db_path: None,
                safe_mode: false,
            }
        );
        assert_eq!(
            parse_launch_args([
                "--db".to_owned(),
                "/tmp/test.db".to_owned(),
                "--safe-mode".to_owned(),
            ]),
            LaunchMode::InProcess {
                db_path: Some(PathBuf::from("/tmp/test.db")),
                safe_mode: true,
            }
        );
        assert_eq!(
            parse_launch_args([
                "--remote".to_owned(),
                "http://127.0.0.1:7420/rpc".to_owned(),
            ]),
            LaunchMode::Remote(EndpointKind::Local(
                "http://127.0.0.1:7420/rpc".to_owned()
            ))
        );
        let default_mode = parse_launch_args(Vec::<String>::new());
        assert!(matches!(default_mode, LaunchMode::InProcess { .. }));
    }

    #[tokio::test]
    async fn boots_in_process_and_reads_ui_snapshot_without_tcp() {
        let (notify_tx, _notify_rx) = mpsc::unbounded_channel();
        let transport = boot_in_process(None, false, notify_tx).await;
        assert!(transport.is_ok());
        if let Ok(transport) = transport {
            let snapshot = transport.get_ui_snapshot().await;
            assert!(snapshot.is_ok());
        }
    }

    fn temp_file(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("nacho-gpui-{label}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn read_file_bounded_reads_small_files() {
        let path = temp_file("small");
        std::fs::write(&path, b"hello").unwrap();
        let bytes = read_file_bounded(&path).await.unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(bytes, b"hello");
    }

    #[tokio::test]
    async fn read_file_bounded_rejects_files_over_the_limit() {
        let path = temp_file("huge");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        let result = read_file_bounded(&path).await;
        let _ = std::fs::remove_file(&path);
        assert!(matches!(result, Err(ClientError::Network(_))));
    }
}

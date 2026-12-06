use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacho_contracts::compute::{ComputeState, ComputeStatus};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::topics;
use nacho_kernel::Context;
use serde_json::json;

use crate::api::{self, CloudflareConfig};
use crate::host::Host;
use crate::manifest::RUNTIME_ID;
use crate::native::ContextHost;
use crate::sync::{self, RemoteChangesPayload};

const COMPUTE_TTL: Duration = Duration::from_secs(5);
const CHANGES_TTL: Duration = Duration::from_secs(8);

struct ComputeEntry {
    value: ComputeStatus,
    updated_at: Instant,
    refreshing: bool,
}

struct ChangesEntry {
    value: RemoteChangesPayload,
    updated_at: Instant,
    refreshing: bool,
}

#[derive(Clone, Default)]
pub(crate) struct RemoteCache {
    compute: Arc<Mutex<HashMap<String, ComputeEntry>>>,
    changes: Arc<Mutex<HashMap<String, ChangesEntry>>>,
}

impl RemoteCache {
    pub(crate) fn invalidate(&self, session_id: &str) {
        self.compute
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub(crate) fn clear(&self) {
        self.compute
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) async fn compute_status(
        &self,
        ctx: Context,
        session_id: &str,
    ) -> Result<ComputeStatus, String> {
        if let Some((cached, should_refresh)) = self.take_compute(session_id) {
            if should_refresh {
                self.spawn_compute_refresh(ctx, session_id.to_owned());
            }
            return Ok(cached);
        }
        let host = ContextHost::new(ctx.clone());
        let config = api::load_config(&host).await.map_err(|e| e.message)?;
        if tokio::runtime::Handle::try_current().is_ok() {
            let optimistic = optimistic_compute(session_id);
            self.insert_compute_pending(session_id, optimistic.clone());
            self.spawn_compute_with_config(ctx, config, session_id.to_owned());
            return Ok(optimistic);
        }
        let fresh = sync::compute_status(&host, &config, session_id).await;
        self.store_compute(session_id.to_owned(), fresh.clone());
        Ok(fresh)
    }

    pub(crate) async fn remote_git_status(
        &self,
        ctx: Context,
        session_id: &str,
    ) -> Result<GitStatusRes, String> {
        let payload = self.load_changes(ctx, session_id).await?;
        Ok(payload.status)
    }

    pub(crate) async fn remote_git_diff(
        &self,
        ctx: Context,
        session_id: &str,
        path: Option<&str>,
    ) -> Result<GitDiffRes, String> {
        let Some(path) = path else {
            return Ok(GitDiffRes::default());
        };
        let payload = self.load_changes(ctx, session_id).await?;
        Ok(payload.diffs.get(path).cloned().unwrap_or_default())
    }

    async fn load_changes(
        &self,
        ctx: Context,
        session_id: &str,
    ) -> Result<RemoteChangesPayload, String> {
        if let Some((cached, should_refresh)) = self.take_changes(session_id) {
            if should_refresh {
                self.spawn_changes_refresh(ctx, session_id.to_owned());
            }
            return Ok(cached);
        }
        let host = ContextHost::new(ctx.clone());
        let config = api::load_config(&host).await.map_err(|e| e.message)?;
        if tokio::runtime::Handle::try_current().is_ok() {
            let empty = RemoteChangesPayload::default();
            self.insert_changes_pending(session_id, empty.clone());
            self.spawn_changes_with_config(ctx, config, session_id.to_owned());
            return Ok(empty);
        }
        let fresh = sync::fetch_remote_changes(&host, &config, session_id).await;
        self.store_changes(session_id.to_owned(), fresh.clone());
        Ok(fresh)
    }

    fn take_compute(&self, session_id: &str) -> Option<(ComputeStatus, bool)> {
        let mut guard = self.compute.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(session_id)?;
        let stale = entry.updated_at.elapsed() >= COMPUTE_TTL;
        let should_refresh = stale && !entry.refreshing;
        if should_refresh {
            entry.refreshing = true;
        }
        Some((entry.value.clone(), should_refresh))
    }

    fn insert_compute_pending(&self, session_id: &str, value: ComputeStatus) {
        self.compute
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                session_id.to_owned(),
                ComputeEntry {
                    value,
                    updated_at: Instant::now(),
                    refreshing: true,
                },
            );
    }

    fn store_compute(&self, session_id: String, value: ComputeStatus) -> bool {
        let mut guard = self.compute.lock().unwrap_or_else(|e| e.into_inner());
        let changed = guard.get(&session_id).is_none_or(|e| e.value != value);
        guard.insert(
            session_id,
            ComputeEntry {
                value,
                updated_at: Instant::now(),
                refreshing: false,
            },
        );
        changed
    }

    fn take_changes(&self, session_id: &str) -> Option<(RemoteChangesPayload, bool)> {
        let mut guard = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(session_id)?;
        let stale = entry.updated_at.elapsed() >= CHANGES_TTL;
        let should_refresh = stale && !entry.refreshing;
        if should_refresh {
            entry.refreshing = true;
        }
        Some((entry.value.clone(), should_refresh))
    }

    fn insert_changes_pending(&self, session_id: &str, value: RemoteChangesPayload) {
        self.changes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                session_id.to_owned(),
                ChangesEntry {
                    value,
                    updated_at: Instant::now(),
                    refreshing: true,
                },
            );
    }

    fn store_changes(&self, session_id: String, value: RemoteChangesPayload) -> bool {
        let mut guard = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        let changed = guard
            .get(&session_id)
            .is_none_or(|e| e.value.status != value.status || e.value.diffs.len() != value.diffs.len());
        guard.insert(
            session_id,
            ChangesEntry {
                value,
                updated_at: Instant::now(),
                refreshing: false,
            },
        );
        changed
    }

    fn spawn_compute_refresh(&self, ctx: Context, session_id: String) {
        let cache = self.clone();
        tokio::spawn(async move {
            let host = ContextHost::new(ctx.clone());
            let Ok(config) = api::load_config(&host).await else {
                cache.invalidate(&session_id);
                return;
            };
            let fresh = sync::compute_status(&host, &config, &session_id).await;
            if cache.store_compute(session_id, fresh) {
                emit_ui_updated(&host).await;
            }
        });
    }

    fn spawn_compute_with_config(
        &self,
        ctx: Context,
        config: CloudflareConfig,
        session_id: String,
    ) {
        let cache = self.clone();
        tokio::spawn(async move {
            let host = ContextHost::new(ctx);
            let fresh = sync::compute_status(&host, &config, &session_id).await;
            if cache.store_compute(session_id, fresh) {
                emit_ui_updated(&host).await;
            }
        });
    }

    fn spawn_changes_refresh(&self, ctx: Context, session_id: String) {
        let cache = self.clone();
        tokio::spawn(async move {
            let host = ContextHost::new(ctx.clone());
            let Ok(config) = api::load_config(&host).await else {
                cache.invalidate(&session_id);
                return;
            };
            let fresh = sync::fetch_remote_changes(&host, &config, &session_id).await;
            if cache.store_changes(session_id, fresh) {
                emit_ui_updated(&host).await;
            }
        });
    }

    fn spawn_changes_with_config(
        &self,
        ctx: Context,
        config: CloudflareConfig,
        session_id: String,
    ) {
        let cache = self.clone();
        tokio::spawn(async move {
            let host = ContextHost::new(ctx);
            let fresh = sync::fetch_remote_changes(&host, &config, &session_id).await;
            if cache.store_changes(session_id, fresh) {
                emit_ui_updated(&host).await;
            }
        });
    }
}

fn optimistic_compute(session_id: &str) -> ComputeStatus {
    ComputeStatus {
        session_id: session_id.to_owned(),
        runtime_id: RUNTIME_ID.to_owned(),
        state: ComputeState::Sleeping,
        tier: Some("isolate".to_owned()),
        instance_size: None,
        detail: Some("Checking remote sandbox...".to_owned()),
        can_sleep: false,
        can_pull_changes: true,
    }
}

async fn emit_ui_updated(host: &ContextHost) {
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "runtime_cache", "id": RUNTIME_ID }),
        )
        .await;
}

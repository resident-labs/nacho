mod ops;
mod paths;
mod storage;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};

pub const ID: &str = "nacho.file-store-local";
pub const VERSION: &str = "0.1.0";

pub struct FileStoreLocalNativePlugin {
    root_dir: PathBuf,
    staging_dir: PathBuf,
    context: Mutex<Option<Context>>,
}

impl FileStoreLocalNativePlugin {
    pub fn new(root_dir: impl Into<PathBuf>, staging_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            staging_dir: staging_dir.into(),
            context: Mutex::new(None),
        }
    }

    fn recovered(&self) -> MutexGuard<'_, Option<Context>> {
        self.context
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mounted(&self) -> Result<Context, KernelError> {
        self.recovered().clone().ok_or_else(|| {
            KernelError::plugin("not_mounted", "file-store-local plugin is not mounted")
        })
    }
}

impl PluginInstance for FileStoreLocalNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![services::FILE_STORE.to_owned()],
            requires: vec![services::STORAGE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::FILE_STORE)?;
            *self.recovered() = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.recovered().take();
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
            if service != services::FILE_STORE {
                return Err(KernelError::plugin(
                    "unknown_service",
                    format!("unsupported service {service}"),
                ));
            }
            let ctx = self.mounted()?;
            ops::dispatch(&ctx, &self.root_dir, &self.staging_dir, method, input).await
        })
    }
}

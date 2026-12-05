use nacho_contracts::agent::{ClearReq, ClearRes, LoopPhase};

use crate::compact;
use crate::host::{Host, HostError};
use crate::store;

pub(crate) async fn clear<H: Host>(host: &H, request: ClearReq) -> Result<ClearRes, HostError> {
    let session_id = request.session_id;
    if store::status(host, &session_id).await?.running {
        return Err(compact::busy(&session_id));
    }
    let Some(mut checkpoint) = store::load(host, &session_id).await? else {
        return Ok(ClearRes {
            session_id,
            cleared: false,
        });
    };
    let cleared = !checkpoint.messages.is_empty()
        || matches!(
            checkpoint.phase,
            LoopPhase::PendingModel | LoopPhase::PendingExec { .. }
        );
    checkpoint.phase = LoopPhase::Idle;
    checkpoint.step = 0;
    checkpoint.messages.clear();
    checkpoint.drop_on_compaction_indices.clear();
    checkpoint.prompt_usage = None;
    checkpoint.external_service = None;
    store::save(host, &checkpoint).await?;
    store::clear_stream(host, &session_id).await;
    store::clear_cancel(host, &session_id).await;
    Ok(ClearRes {
        session_id,
        cleared,
    })
}

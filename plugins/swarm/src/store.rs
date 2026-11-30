use nacho_contracts::services;
use nacho_contracts::storage::{
    KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq, LogAppendReq, LogAppendRes, LogReadReq,
    LogReadRes,
};
use nacho_contracts::swarm::{SwarmBoard, SwarmMessage};
use serde_json::json;

use crate::host::{Host, HostError, call_json, call_void, decode, encode};

const NS_BOARDS: &str = "swarm_boards";
const NS_SESSION_INDEX: &str = "swarm_session_board";
const NS_META: &str = "swarm_meta";
const SEQ_KEY: &str = "board_seq";

pub(crate) async fn next_board_id<H: Host>(
    host: &H,
    coordinator_session_id: &str,
) -> Result<String, HostError> {
    let req = KvGetReq {
        namespace: NS_META.to_owned(),
        key: SEQ_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let next = res
        .value
        .and_then(|value| value.as_u64())
        .unwrap_or(0)
        .saturating_add(1);
    let put = KvPutReq {
        namespace: NS_META.to_owned(),
        key: SEQ_KEY.to_owned(),
        value: json!(next),
    };
    call_void(host, services::STORAGE, "kv_put", &put).await?;
    let mut hash: u32 = 0x811c_9dc5;
    for byte in coordinator_session_id.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let tag: String = format!("{hash:06x}").chars().take(6).collect();
    Ok(format!("swarm-{tag}-{next}"))
}

pub(crate) async fn save_board<H: Host>(host: &H, board: &SwarmBoard) -> Result<(), HostError> {
    let put = KvPutReq {
        namespace: NS_BOARDS.to_owned(),
        key: board.board_id.clone(),
        value: encode(board)?,
    };
    call_void(host, services::STORAGE, "kv_put", &put).await
}

pub(crate) async fn bind_session<H: Host>(
    host: &H,
    session_id: &str,
    board_id: &str,
) -> Result<(), HostError> {
    let put = KvPutReq {
        namespace: NS_SESSION_INDEX.to_owned(),
        key: session_id.to_owned(),
        value: json!(board_id),
    };
    call_void(host, services::STORAGE, "kv_put", &put).await
}

pub(crate) async fn board_id_for_session<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let req = KvGetReq {
        namespace: NS_SESSION_INDEX.to_owned(),
        key: session_id.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res
        .value
        .and_then(|value| value.as_str().map(str::to_owned)))
}

pub(crate) async fn load_board<H: Host>(
    host: &H,
    board_id: &str,
) -> Result<Option<SwarmBoard>, HostError> {
    let req = KvGetReq {
        namespace: NS_BOARDS.to_owned(),
        key: board_id.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => Ok(Some(decode(value)?)),
        None => Ok(None),
    }
}

pub(crate) async fn list_boards<H: Host>(host: &H) -> Result<Vec<SwarmBoard>, HostError> {
    let req = KvListReq {
        namespace: NS_BOARDS.to_owned(),
        prefix: String::new(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut boards = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        if let Ok(board) = serde_json::from_value::<SwarmBoard>(entry.value) {
            boards.push(board);
        }
    }
    boards.sort_by_key(|board| std::cmp::Reverse(board.board_id.clone()));
    Ok(boards)
}

pub(crate) async fn append_message<H: Host>(
    host: &H,
    board_id: &str,
    author: &str,
    body: &str,
    mentions: Vec<String>,
) -> Result<SwarmMessage, HostError> {
    let stream = board_stream(board_id);
    let data = json!({
        "board_id": board_id,
        "author": author,
        "body": body,
        "mentions": &mentions
    });
    let req = LogAppendReq {
        stream,
        data,
        expected_seq: None,
    };
    let res: LogAppendRes = call_json(host, services::STORAGE, "log_append", &req).await?;
    Ok(SwarmMessage {
        seq: res.seq,
        board_id: board_id.to_owned(),
        author: author.to_owned(),
        body: body.to_owned(),
        mentions,
    })
}

pub(crate) async fn read_messages<H: Host>(
    host: &H,
    board_id: &str,
    after_seq: u64,
    limit: Option<usize>,
) -> Result<Vec<SwarmMessage>, HostError> {
    let req = LogReadReq {
        stream: board_stream(board_id),
        after_seq,
        limit,
    };
    let res: LogReadRes = call_json(host, services::STORAGE, "log_read", &req).await?;
    let mut messages = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        let author = entry
            .data
            .get("author")
            .and_then(|value| value.as_str())
            .unwrap_or("system")
            .to_owned();
        let body = entry
            .data
            .get("body")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned();
        let mentions = entry
            .data
            .get("mentions")
            .and_then(|value| serde_json::from_value::<Vec<String>>(value.clone()).ok())
            .unwrap_or_default();
        messages.push(SwarmMessage {
            seq: entry.seq,
            board_id: board_id.to_owned(),
            author,
            body,
            mentions,
        });
    }
    Ok(messages)
}

fn board_stream(board_id: &str) -> String {
    format!("swarm:{board_id}")
}

use std::collections::BTreeMap;

use futures_util::{Stream, StreamExt};
use nacho_kernel::KernelError;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::compute_ops;

pub const MAX_DAEMON_ERROR_BYTES: usize = 64 * 1024;
pub const MAX_DAEMON_READ_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DAEMON_WRITE_DELETE_BYTES: usize = 64 * 1024;
pub const MAX_DAEMON_LIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DAEMON_SIZES_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DAEMON_SNAPSHOT_BYTES: usize = 12 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct DaemonOkRes {
    ok: bool,
}

#[derive(Debug, Deserialize)]
struct DaemonReadRes {
    ok: bool,
    content: String,
}

#[derive(Debug, Deserialize)]
struct DaemonListRes {
    ok: bool,
    files: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DaemonSizesRes {
    ok: bool,
    sizes: BTreeMap<String, u64>,
}

#[derive(Debug, Deserialize)]
struct DaemonSnapshotRes {
    ok: bool,
    files: BTreeMap<String, String>,
}

pub fn response_cap_for_status(status: u16, max_ok_bytes: usize) -> usize {
    if status >= 400 {
        MAX_DAEMON_ERROR_BYTES
    } else {
        max_ok_bytes
    }
}

pub fn check_content_length(
    header_value: Option<&str>,
    max_bytes: usize,
    label: &str,
) -> Result<(), KernelError> {
    if let Some(raw) = header_value
        && let Ok(len) = raw.trim().parse::<usize>()
        && len > max_bytes
    {
        return Err(KernelError::plugin(
            "response_too_large",
            format!("{label} content-length {len} exceeded {max_bytes} byte limit"),
        ));
    }
    Ok(())
}

pub async fn read_bounded_stream<S, E>(
    mut stream: S,
    max_bytes: usize,
    label: &str,
) -> Result<String, KernelError>
where
    S: Stream<Item = Result<Vec<u8>, E>> + Unpin,
    E: std::fmt::Display,
{
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|err| {
            KernelError::plugin("container_response_failed", format!("{label}: {err}"))
        })?;
        if buf.len().saturating_add(bytes.len()) > max_bytes {
            return Err(KernelError::plugin(
                "response_too_large",
                format!("{label} exceeded {max_bytes} byte limit"),
            ));
        }
        buf.extend_from_slice(&bytes);
    }
    String::from_utf8(buf).map_err(|err| {
        KernelError::plugin("container_response_invalid", format!("{label}: {err}"))
    })
}

fn decode_daemon_ok<T: DeserializeOwned>(status: u16, text: &str) -> Result<T, KernelError> {
    if status >= 400 {
        let (_, code, message) =
            compute_ops::parse_do_error(status, text, "container_request_failed");
        return Err(KernelError::plugin(code, message));
    }
    serde_json::from_str(text).map_err(|err| {
        KernelError::plugin(
            "invalid_daemon_response",
            format!("malformed daemon file response: {err}"),
        )
    })
}

fn ensure_ok_flag(ok: bool, endpoint: &str) -> Result<(), KernelError> {
    if ok {
        Ok(())
    } else {
        Err(KernelError::plugin(
            "invalid_daemon_response",
            format!("daemon {endpoint} returned ok=false with success status"),
        ))
    }
}

pub fn parse_daemon_ok_ack(status: u16, text: &str, endpoint: &str) -> Result<(), KernelError> {
    let parsed: DaemonOkRes = decode_daemon_ok(status, text)?;
    ensure_ok_flag(parsed.ok, endpoint)
}

pub fn parse_daemon_read_file(status: u16, text: &str) -> Result<Option<String>, KernelError> {
    if status == 404 {
        return Ok(None);
    }
    let parsed: DaemonReadRes = decode_daemon_ok(status, text)?;
    ensure_ok_flag(parsed.ok, "/files/read")?;
    Ok(Some(parsed.content))
}

pub fn parse_daemon_list_files(status: u16, text: &str) -> Result<Vec<String>, KernelError> {
    let parsed: DaemonListRes = decode_daemon_ok(status, text)?;
    ensure_ok_flag(parsed.ok, "/files/list")?;
    Ok(parsed.files)
}

pub fn parse_daemon_file_sizes(
    status: u16,
    text: &str,
) -> Result<BTreeMap<String, u64>, KernelError> {
    let parsed: DaemonSizesRes = decode_daemon_ok(status, text)?;
    ensure_ok_flag(parsed.ok, "/files/sizes")?;
    Ok(parsed.sizes)
}

pub fn parse_daemon_snapshot(
    status: u16,
    text: &str,
) -> Result<BTreeMap<String, String>, KernelError> {
    let parsed: DaemonSnapshotRes = decode_daemon_ok(status, text)?;
    ensure_ok_flag(parsed.ok, "/files/snapshot")?;
    Ok(parsed.files)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::future::Future;

    use futures_util::stream;

    use super::*;

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
                return out;
            }
        }
    }

    #[test]
    fn bounded_stream_reads_within_cap_and_rejects_oversized_body_or_header() {
        let ok_stream = stream::iter(vec![
            Ok::<Vec<u8>, &str>(b"{\"ok\":true,".to_vec()),
            Ok(b"\"content\":\"hi\"}".to_vec()),
        ]);
        let body = run(read_bounded_stream(ok_stream, 64, "/files/read")).unwrap();
        assert_eq!(body, r#"{"ok":true,"content":"hi"}"#);

        let too_big_stream = stream::iter(vec![
            Ok::<Vec<u8>, &str>(vec![b'a'; 40]),
            Ok(vec![b'b'; 40]),
        ]);
        let err = run(read_bounded_stream(too_big_stream, 64, "/files/read")).unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "response_too_large"));

        let err_cap = response_cap_for_status(500, MAX_DAEMON_SNAPSHOT_BYTES);
        assert_eq!(err_cap, MAX_DAEMON_ERROR_BYTES);
        let ok_cap = response_cap_for_status(200, MAX_DAEMON_SNAPSHOT_BYTES);
        assert_eq!(ok_cap, MAX_DAEMON_SNAPSHOT_BYTES);

        let hdr_err = check_content_length(Some("99999999"), MAX_DAEMON_READ_BYTES, "/files/read")
            .unwrap_err();
        assert!(
            matches!(hdr_err, KernelError::Plugin { ref code, .. } if code == "response_too_large")
        );
    }

    #[test]
    fn typed_daemon_decoders_accept_valid_and_reject_malformed_payloads() {
        assert_eq!(
            parse_daemon_read_file(404, r#"{"ok":false,"code":"not_found"}"#).unwrap(),
            None
        );
        assert_eq!(
            parse_daemon_read_file(200, r#"{"ok":true,"content":"hello"}"#).unwrap(),
            Some("hello".to_owned())
        );
        assert_eq!(
            parse_daemon_list_files(200, r#"{"ok":true,"files":["a.rs","b.rs"]}"#).unwrap(),
            vec!["a.rs".to_owned(), "b.rs".to_owned()]
        );
        let sizes = parse_daemon_file_sizes(
            200,
            r#"{"ok":true,"sizes":{"a.rs":12,"big.bin":5000000000}}"#,
        )
        .unwrap();
        assert_eq!(sizes.get("a.rs"), Some(&12));
        assert_eq!(sizes.get("big.bin"), Some(&5_000_000_000_u64));
        let snap = parse_daemon_snapshot(200, r#"{"ok":true,"files":{"a.rs":"fn a(){}"}}"#).unwrap();
        assert_eq!(snap.get("a.rs").map(String::as_str), Some("fn a(){}"));
        parse_daemon_ok_ack(200, r#"{"ok":true}"#, "/files/write").unwrap();

        for bad in [
            parse_daemon_read_file(200, r#"{"ok":true}"#).map(|_| ()),
            parse_daemon_read_file(200, r#"{"ok":false,"content":"x"}"#).map(|_| ()),
            parse_daemon_list_files(200, r#"{"ok":true}"#).map(|_| ()),
            parse_daemon_list_files(200, r#"{"ok":true,"files":[123]}"#).map(|_| ()),
            parse_daemon_file_sizes(200, r#"{"ok":true,"sizes":{"a.rs":"bad"}}"#).map(|_| ()),
            parse_daemon_snapshot(200, r#"{"ok":true,"files":{"a.rs":42}}"#).map(|_| ()),
            parse_daemon_ok_ack(200, r#"{"ok":false}"#, "/files/delete"),
        ] {
            let err = bad.unwrap_err();
            assert!(
                matches!(err, KernelError::Plugin { ref code, .. } if code == "invalid_daemon_response"),
                "unexpected error: {err:?}"
            );
        }

        let http_err = parse_daemon_snapshot(
            413,
            r#"{"ok":false,"code":"snapshot_too_large","error":"snapshot_too_large","message":"detailed reason"}"#,
        )
        .unwrap_err();
        assert!(
            matches!(
                http_err,
                KernelError::Plugin { ref code, ref message }
                    if code == "snapshot_too_large" && message == "detailed reason"
            ),
            "unexpected error: {http_err:?}"
        );
        assert_eq!(compute_ops::plugin_error_status("snapshot_too_large"), 413);
        assert_eq!(compute_ops::plugin_error_status("sizes_too_large"), 413);
        assert_eq!(compute_ops::plugin_error_status("response_too_large"), 413);
    }
}

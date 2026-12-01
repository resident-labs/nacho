use std::fs::OpenOptions;
use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::StreamExt;
use nacho_contracts::file_store::{
    AttachmentRef, MAX_FILE_BYTES, PutFileReq, ResolveLocalReq, ResolveLocalRes,
};
use nacho_contracts::services;
use nacho_kernel::{KernelError, Payload};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::server::AppState;

const MAX_TOKEN_LEN: usize = 128;
const MAX_FILENAME_BYTES: usize = 200;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

struct StagedFileGuard {
    path: PathBuf,
}

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

struct StagedUpload {
    name: String,
    _guard: StagedFileGuard,
}

struct FileResponseSpec<'a> {
    resolved: &'a ResolveLocalRes,
    total_len: u64,
    content_len: u64,
    range: Option<(u64, u64)>,
    download: bool,
}

pub fn default_file_staging_dir() -> PathBuf {
    std::env::temp_dir().join(format!("nacho-staging-{}", std::process::id()))
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/files/{id}", get(get_file))
        .route(
            "/files",
            post(upload_file).layer(DefaultBodyLimit::disable()),
        )
}

async fn get_file(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !is_valid_token(&id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid_file_id");
    }
    let input = match Payload::json(&ResolveLocalReq { id }) {
        Ok(payload) => payload,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    let output = match state
        .kernel
        .call_service(services::FILE_STORE, "resolve_local", input)
        .await
    {
        Ok(payload) => payload,
        Err(err) => return file_store_error_response(&err),
    };
    let resolved: ResolveLocalRes = match output.parse_json() {
        Ok(res) => res,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    let (mut file, total_len) = match open_file_nofollow(Path::new(&resolved.host_path)) {
        Ok(pair) => pair,
        Err(resp) => return *resp,
    };
    let (content_len, range) = match resolve_range(&headers, total_len, &mut file).await {
        Ok(spec) => spec,
        Err(resp) => return *resp,
    };
    let spec = FileResponseSpec {
        resolved: &resolved,
        total_len,
        content_len,
        range,
        download: is_download_requested(&uri),
    };
    build_file_response(file, &spec)
}

async fn upload_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !has_file_store(&state) {
        return json_error(
            StatusCode::NOT_IMPLEMENTED,
            "service.file_store is not mounted",
        );
    }
    let Some(scope_id) = extract_scope_id(&headers) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid_scope_id");
    };
    let name = match extract_file_name(&headers) {
        Ok(name) => name,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    let mime_type = extract_mime_type(&headers);
    let staged = match stage_upload_body(&state.file_staging_dir, body).await {
        Ok(staged) => staged,
        Err(resp) => return *resp,
    };
    let req = PutFileReq {
        scope_id,
        name,
        mime_type,
        bytes_base64: None,
        staged_name: Some(staged.name.clone()),
    };
    let input = match Payload::json(&req) {
        Ok(payload) => payload,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    let output = match state
        .kernel
        .call_service(services::FILE_STORE, "put", input)
        .await
    {
        Ok(payload) => payload,
        Err(err) => return file_store_error_response(&err),
    };
    match output.parse_json::<AttachmentRef>() {
        Ok(attachment) => (StatusCode::OK, Json(attachment)).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

fn has_file_store(state: &AppState) -> bool {
    state
        .kernel
        .status()
        .active_services
        .iter()
        .any(|service| service == services::FILE_STORE)
}

fn extract_scope_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-scope-id")
        .and_then(|val| val.to_str().ok())
        .filter(|val| is_valid_token(val))
        .map(str::to_owned)
}

fn extract_mime_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned()
}

fn extract_file_name(headers: &HeaderMap) -> Result<String, &'static str> {
    let Some(raw) = headers.get("x-file-name") else {
        return Ok("file".to_owned());
    };
    let text = raw.to_str().map_err(|_| "invalid_file_name")?;
    let decoded = percent_decode(text)?;
    Ok(sanitize_file_name(&decoded))
}

async fn stage_upload_body(staging_dir: &Path, body: Body) -> Result<StagedUpload, Box<Response>> {
    ensure_private_dir(staging_dir)
        .map_err(|err| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())))?;
    let name = generate_staging_name()
        .map_err(|_| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, "staging_name_failed")))?;
    let path = staging_dir.join(&name);
    let std_file = create_private_file(&path)
        .map_err(|err| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())))?;
    let guard = StagedFileGuard { path };
    let mut file = tokio::fs::File::from_std(std_file);
    let mut stream = body.into_data_stream();
    let mut total: u64 = 0;
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res
            .map_err(|_| Box::new(json_error(StatusCode::BAD_REQUEST, "invalid_upload_stream")))?;
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_FILE_BYTES {
            drop(file);
            return Err(Box::new(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "file_too_large",
            )));
        }
        file.write_all(&chunk)
            .await
            .map_err(|err| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())))?;
    }
    file.flush()
        .await
        .map_err(|err| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())))?;
    drop(file);
    Ok(StagedUpload {
        name,
        _guard: guard,
    })
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn generate_staging_name() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    Ok(format!("stage_{hex}.tmp"))
}

fn open_file_nofollow(path: &Path) -> Result<(tokio::fs::File, u64), Box<Response>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(|err| Box::new(map_open_error(err)))?;
    let meta = file
        .metadata()
        .map_err(|err| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())))?;
    if !meta.is_file() {
        return Err(Box::new(json_error(
            StatusCode::FORBIDDEN,
            "not_a_regular_file",
        )));
    }
    Ok((tokio::fs::File::from_std(file), meta.len()))
}

fn map_open_error(err: std::io::Error) -> Response {
    if err.kind() == ErrorKind::NotFound {
        return json_error(StatusCode::NOT_FOUND, "file_not_found");
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ELOOP) {
        return json_error(StatusCode::FORBIDDEN, "symlink_not_allowed");
    }
    json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
}

async fn resolve_range(
    headers: &HeaderMap,
    total_len: u64,
    file: &mut tokio::fs::File,
) -> Result<(u64, Option<(u64, u64)>), Box<Response>> {
    let Some(raw) = headers.get(header::RANGE) else {
        return Ok((total_len, None));
    };
    let text = raw
        .to_str()
        .map_err(|_| Box::new(range_not_satisfiable(total_len)))?;
    let (start, end) = parse_byte_range(text, total_len)
        .ok_or_else(|| Box::new(range_not_satisfiable(total_len)))?;
    file.seek(SeekFrom::Start(start))
        .await
        .map_err(|err| Box::new(json_error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())))?;
    Ok((end - start + 1, Some((start, end))))
}

fn parse_byte_range(raw: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = raw.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start_str, end_str) = spec.split_once('-')?;
    let start_str = start_str.trim();
    let end_str = end_str.trim();
    if start_str.is_empty() {
        let suffix: u64 = end_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        return Some((total_len.saturating_sub(suffix), total_len - 1));
    }
    let start: u64 = start_str.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_str.is_empty() {
        total_len - 1
    } else {
        let parsed: u64 = end_str.parse().ok()?;
        if parsed < start {
            return None;
        }
        parsed.min(total_len - 1)
    };
    Some((start, end))
}

fn range_not_satisfiable(total_len: u64) -> Response {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(header::CONTENT_RANGE, format!("bytes */{total_len}"))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::RANGE_NOT_SATISFIABLE.into_response())
}

fn build_file_response(file: tokio::fs::File, spec: &FileResponseSpec<'_>) -> Response {
    let status = if spec.range.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mime = HeaderValue::from_str(&spec.resolved.mime_type)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, spec.content_len.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if let Some((start, end)) = spec.range {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{}", spec.total_len),
        );
    }
    if is_sandboxed_mime(&spec.resolved.mime_type) {
        builder = builder.header(header::CONTENT_SECURITY_POLICY, "sandbox");
    }
    if spec.download {
        let disposition = content_disposition_attachment(&spec.resolved.name);
        builder = builder.header(header::CONTENT_DISPOSITION, disposition);
    }
    builder
        .body(Body::from_stream(file_byte_stream(file, spec.content_len)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn file_byte_stream(
    file: tokio::fs::File,
    remaining: u64,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::unfold((file, remaining), |(mut file, left)| async move {
        if left == 0 {
            return None;
        }
        let to_read =
            usize::try_from(left.min(STREAM_CHUNK_BYTES as u64)).unwrap_or(STREAM_CHUNK_BYTES);
        let mut buf = vec![0_u8; to_read];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(read_len) => {
                buf.truncate(read_len);
                let next_left = left.saturating_sub(read_len as u64);
                Some((Ok(Bytes::from(buf)), (file, next_left)))
            }
            Err(err) => Some((Err(err), (file, 0))),
        }
    })
}

fn is_valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_download_requested(uri: &Uri) -> bool {
    uri.query().is_some_and(|query| {
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .any(|(key, val)| key == "download" && val == "1")
    })
}

fn is_sandboxed_mime(mime: &str) -> bool {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "text/html" | "application/xhtml+xml" | "image/svg+xml"
    )
}

fn content_disposition_attachment(name: &str) -> String {
    let clean: String = name.chars().filter(|ch| !ch.is_control()).collect();
    let clean = if clean.is_empty() {
        "file"
    } else {
        clean.as_str()
    };
    let ascii: String = clean
        .chars()
        .map(|ch| {
            if (ch.is_ascii_graphic() || ch == ' ') && !matches!(ch, '"' | '\\' | ';') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let ascii = if ascii.trim().is_empty() {
        "file"
    } else {
        ascii.as_str()
    };
    let encoded = rfc5987_encode(clean);
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn rfc5987_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if is_rfc5987_attr_char(*byte) {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)].to_ascii_uppercase()));
            out.push(char::from(
                HEX_DIGITS[usize::from(byte & 0x0f)].to_ascii_uppercase(),
            ));
        }
    }
    out
}

fn is_rfc5987_attr_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn percent_decode(input: &str) -> Result<String, &'static str> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = bytes
                .get(idx + 1)
                .and_then(|b| hex_nibble(*b))
                .ok_or("invalid_file_name")?;
            let lo = bytes
                .get(idx + 2)
                .and_then(|b| hex_nibble(*b))
                .ok_or("invalid_file_name")?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid_file_name")
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn sanitize_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut clean: String = base.chars().filter(|ch| !ch.is_control()).collect();
    while clean.contains("..") {
        clean = clean.replace("..", "_");
    }
    let trimmed = clean.trim();
    if trimmed.is_empty() || trimmed == "." {
        return "file".to_owned();
    }
    truncate_utf8(trimmed, MAX_FILENAME_BYTES)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn file_store_error_response(error: &KernelError) -> Response {
    let status = match error {
        KernelError::ServiceNotFound(_) => StatusCode::NOT_IMPLEMENTED,
        KernelError::Plugin { code, .. } => match code.as_str() {
            "not_found" => StatusCode::NOT_FOUND,
            "invalid_input" | "invalid_path" => StatusCode::BAD_REQUEST,
            "payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        },
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json_error(status, &error.to_string())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

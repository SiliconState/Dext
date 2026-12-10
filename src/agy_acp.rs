//! Official Antigravity CLI (`agy acp --stdio`) transport adapter and loopback
//! MCP HTTP tool bridge.
//!
//! Dext owns the workspace sandbox, approvals, mutation previews, Git recovery
//! checkpoints, tool journal, privacy redaction, and session history. `agy acp`
//! runs in a private empty working directory with `--include-default-customizations=false`;
//! Dext exposes its active provider tool catalog over a loopback-only HTTP MCP
//! server authenticated with a per-session 256-bit Bearer token and rejects any
//! non-Dext ACP tool permission requests.

use crate::process_tree::{ChildProcessTree, configure_tokio_process_group};
use crate::{ThinkingEffort, Usage};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

pub(crate) const AGY_DEFAULT_MODEL: &str = "gemini-4-neon";
pub(crate) const AGY_BUILTIN_PROFILE_MARKER: &str = "agy";
pub(crate) const AGY_DEFAULT_BASE_URL: &str = "stdio://agy";
pub(crate) const AGY_MCP_SERVER_NAME: &str = "dext";

const ACP_MAX_LINE_BYTES: usize = crate::PROVIDER_JSON_BODY_CAP;
const ACP_STDERR_TAIL_CAP: usize = 16 * 1024;
const MCP_MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MCP_MAX_CONNECTIONS: usize = 32;
const MCP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const ACP_CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub(crate) struct McpToolSpec {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) input_schema: Value,
}

#[derive(Debug)]
pub(crate) struct McpToolCall {
    pub(crate) name: String,
    pub(crate) arguments: Value,
    pub(crate) prompt_id: u64,
    pub(crate) reply_tx: oneshot::Sender<McpToolReply>,
}

#[derive(Debug, Clone)]
pub(crate) struct McpToolReply {
    pub(crate) text: String,
    pub(crate) is_error: bool,
    pub(crate) images: Vec<(String, String)>,
}

pub(crate) struct AgyStartConfig {
    pub(crate) binary: PathBuf,
    pub(crate) model: String,
    pub(crate) effort: ThinkingEffort,
    pub(crate) system_prompt_append: String,
    pub(crate) tools: Vec<McpToolSpec>,
    pub(crate) system_signature: String,
    pub(crate) startup_timeout: Duration,
}

#[derive(Debug)]
pub(crate) enum AgyPromptMessage {
    TextDelta(String),
    ThinkingDelta(String),
    ContextWindow(u64),
    ClientRequest(Value),
    PromptDone {
        stop_reason: Option<String>,
        usage: Usage,
    },
    RpcError(String),
    ProcessExited(String),
}

pub(crate) fn resolve_agy_binary() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("DEXT_AGY_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_absolute()
                || candidate.components().count() > 1
                || trimmed.starts_with('.')
            {
                return absolute_executable(&candidate);
            }
            if !trimmed.contains(std::path::MAIN_SEPARATOR)
                && !trimmed.contains('/')
                && let Some(found) = find_on_path(trimmed)
            {
                return Some(found);
            }
            return None;
        }
    }
    find_on_path("agy")
}

pub(crate) fn agy_binary_available() -> bool {
    resolve_agy_binary().is_some()
}

pub(crate) fn resolve_agy_base_url(default_base_url: &str) -> String {
    if let Ok(raw) = std::env::var("DEXT_AGY_PATH") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return format!("stdio://{trimmed}");
        }
    }
    let trimmed = default_base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        AGY_DEFAULT_BASE_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let candidates: Vec<String> = {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
            vec![name.to_string()]
        } else {
            vec![
                format!("{name}.exe"),
                format!("{name}.cmd"),
                format!("{name}.bat"),
                name.to_string(),
            ]
        }
    };
    #[cfg(not(windows))]
    let candidates: Vec<String> = vec![name.to_string()];

    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for candidate in &candidates {
            let full = dir.join(candidate);
            if let Some(path) = absolute_executable(&full) {
                return Some(path);
            }
        }
    }
    None
}

fn absolute_executable(path: &Path) -> Option<PathBuf> {
    // Resolve relative PATH entries and overrides before the child changes cwd.
    let path = std::path::absolute(path).ok()?;
    is_executable_file(&path).then_some(path)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    let has_execute_permission = {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let has_execute_permission = true;
    meta.is_file() && has_execute_permission
}

fn random_hex_token(byte_len: usize) -> Result<String> {
    let mut bytes = vec![0u8; byte_len];
    getrandom::fill(&mut bytes).context("generate random MCP bearer token")?;
    let mut out = String::with_capacity(byte_len * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_loopback_host_header(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() {
        return false;
    }
    let valid_port = |port: &str| {
        !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok()
    };
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split_once(']').is_some_and(|(host, tail)| {
            host == "::1" && (tail.is_empty() || tail.strip_prefix(':').is_some_and(valid_port))
        });
    }
    let (name, port) = host
        .split_once(':')
        .map_or((host, None), |(name, port)| (name, Some(port)));
    port.is_none_or(valid_port) && (name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1")
}

struct IsolatedDir {
    path: PathBuf,
}

impl IsolatedDir {
    fn create() -> Result<Self> {
        let nonce = random_hex_token(12)?;
        let path = std::env::temp_dir().join(format!("dext-agy-{}-{nonce}", std::process::id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .with_context(|| format!("create isolated agy cwd {}", path.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(&path)
                .with_context(|| format!("create isolated agy cwd {}", path.display()))?;
        }
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for IsolatedDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct McpToolServer {
    url: String,
    bearer_token: String,
    allowed_names: HashSet<String>,
    active_prompt: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for McpToolServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl McpToolServer {
    async fn start(tools: Vec<McpToolSpec>) -> Result<(Self, mpsc::Receiver<McpToolCall>)> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("bind loopback MCP tool server")?;
        let port = listener.local_addr()?.port();
        let bearer_token = random_hex_token(32)?;
        let allowed_names: HashSet<String> = tools.iter().map(|t| t.name.clone()).collect();
        let tools_json: Arc<Vec<Value>> = Arc::new(
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "inputSchema": tool.input_schema,
                    })
                })
                .collect(),
        );
        let allowed_arc = Arc::new(allowed_names.clone());
        let expected_auth = Arc::new(format!("Bearer {bearer_token}"));
        let (call_tx, call_rx) = mpsc::channel(MCP_MAX_CONNECTIONS);
        let active_prompt = Arc::new(AtomicU64::new(0));
        let prompt = Arc::clone(&active_prompt);
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = connections.join_next(), if !connections.is_empty() => {},
                    accepted = listener.accept(), if connections.len() < MCP_MAX_CONNECTIONS => {
                        let Ok((stream, _addr)) = accepted else { break; };
                        let tools_json = Arc::clone(&tools_json);
                        let allowed = Arc::clone(&allowed_arc);
                        let expected_auth = Arc::clone(&expected_auth);
                        let call_tx = call_tx.clone();
                        let prompt = Arc::clone(&prompt);
                        let accepted_prompt = prompt.load(Ordering::Acquire);
                        connections.spawn(async move {
                            let _ = handle_mcp_connection(
                                stream, &expected_auth, &tools_json, &allowed, &call_tx,
                                &prompt, accepted_prompt,
                            ).await;
                        });
                    }
                }
            }
        });

        Ok((
            Self {
                url: format!("http://127.0.0.1:{port}/mcp"),
                bearer_token,
                allowed_names,
                active_prompt,
                task,
            },
            call_rx,
        ))
    }

    fn acp_server_entry(&self) -> Value {
        json!({
            "type": "http",
            "name": AGY_MCP_SERVER_NAME,
            "url": self.url,
            "headers": [
                {
                    "name": "Authorization",
                    "value": format!("Bearer {}", self.bearer_token)
                }
            ]
        })
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> Result<(String, Vec<(String, String)>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut header_end = None;
    let mut tmp = [0u8; 4096];
    while header_end.is_none() {
        let n = tokio::time::timeout(MCP_IO_TIMEOUT, stream.read(&mut tmp))
            .await
            .map_err(|_| anyhow!("MCP HTTP header timeout"))??;
        if n == 0 {
            bail!("MCP HTTP connection closed before headers");
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            bail!("MCP HTTP headers too large");
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
        }
    }
    let header_end = header_end.expect("header end located");
    let header_str = std::str::from_utf8(&buf[..header_end - 4])
        .context("MCP HTTP headers are not valid UTF-8")?;
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut request = request_line.split_ascii_whitespace();
    let (Some(method), Some("/mcp"), Some("HTTP/1.1" | "HTTP/1.0"), None) = (
        request.next(),
        request.next(),
        request.next(),
        request.next(),
    ) else {
        bail!("invalid MCP HTTP request line");
    };
    let mut headers = Vec::new();
    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let (name, val) = line.split_once(':').context("invalid MCP HTTP header")?;
        if name.is_empty() || name.trim() != name {
            bail!("invalid MCP HTTP header name");
        }
        let name = name.to_ascii_lowercase();
        let val = val.trim();
        match name.as_str() {
            "content-length" => {
                if content_length.is_some()
                    || val.is_empty()
                    || !val.bytes().all(|b| b.is_ascii_digit())
                {
                    bail!("invalid or repeated MCP Content-Length");
                }
                content_length = Some(val.parse::<usize>().context("invalid MCP Content-Length")?);
            }
            "transfer-encoding" => {
                if chunked || !val.eq_ignore_ascii_case("chunked") {
                    bail!("unsupported or repeated MCP Transfer-Encoding");
                }
                chunked = true;
            }
            _ => {}
        }
        headers.push((name, val.to_string()));
    }
    if chunked && content_length.is_some() {
        bail!("ambiguous MCP HTTP body framing");
    }

    let mut body = buf[header_end..].to_vec();
    if chunked {
        body = decode_chunked_body(stream, body).await?;
    } else {
        let len = content_length.unwrap_or(0);
        if len > MCP_MAX_REQUEST_BYTES {
            bail!("MCP HTTP request body exceeds limit");
        }
        while body.len() < len {
            let remaining = len - body.len();
            let read_len = remaining.min(tmp.len());
            let n = tokio::time::timeout(MCP_IO_TIMEOUT, stream.read(&mut tmp[..read_len]))
                .await
                .map_err(|_| anyhow!("MCP HTTP body timeout"))??;
            if n == 0 {
                bail!("MCP HTTP body truncated");
            }
            body.extend_from_slice(&tmp[..n]);
        }
        if body.len() != len {
            bail!("unexpected data after MCP HTTP request body");
        }
    }
    Ok((method.to_string(), headers, body))
}

async fn decode_chunked_body(stream: &mut TcpStream, mut raw: Vec<u8>) -> Result<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut cursor = 0usize;
    loop {
        while raw[cursor..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .is_none()
        {
            let n = tokio::time::timeout(MCP_IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| anyhow!("MCP chunked size timeout"))??;
            if n == 0 {
                bail!("MCP chunked stream truncated");
            }
            raw.extend_from_slice(&tmp[..n]);
            if raw.len() > MCP_MAX_REQUEST_BYTES + 64 * 1024 {
                bail!("MCP chunked body exceeds limit");
            }
        }
        let line_rel = raw[cursor..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("CRLF present");
        let size_line = std::str::from_utf8(&raw[cursor..cursor + line_rel])
            .context("invalid chunk size UTF-8")?;
        let size_hex = size_line.split(';').next().unwrap_or_default().trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).context("invalid chunk size hex")?;
        cursor += line_rel + 2;
        if chunk_len == 0 {
            // Dext does not consume trailers or pipeline another request.
            while raw.len() < cursor + 2 {
                let n = stream.read(&mut tmp[..cursor + 2 - raw.len()]).await?;
                if n == 0 {
                    bail!("MCP chunked stream missing final CRLF");
                }
                raw.extend_from_slice(&tmp[..n]);
            }
            if &raw[cursor..] != b"\r\n" {
                bail!("unexpected trailer or data after MCP chunked request");
            }
            break;
        }
        if decoded.len().saturating_add(chunk_len) > MCP_MAX_REQUEST_BYTES {
            bail!("MCP chunked body exceeds limit");
        }
        let needed = cursor + chunk_len + 2;
        while raw.len() < needed {
            let n = tokio::time::timeout(MCP_IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| anyhow!("MCP chunked payload timeout"))??;
            if n == 0 {
                bail!("MCP chunked payload truncated");
            }
            raw.extend_from_slice(&tmp[..n]);
            if raw.len() > MCP_MAX_REQUEST_BYTES + 64 * 1024 {
                bail!("MCP chunked body exceeds limit");
            }
        }
        if &raw[needed - 2..needed] != b"\r\n" {
            bail!("missing MCP chunk terminator");
        }
        decoded.extend_from_slice(&raw[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
    }
    Ok(decoded)
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> Result<()> {
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
        body.len()
    );
    if let Some(ct) = content_type {
        header.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    header.push_str("\r\n");
    tokio::time::timeout(MCP_IO_TIMEOUT, async {
        stream.write_all(header.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.flush().await
    })
    .await
    .context("timed out writing MCP response")??;
    Ok(())
}

async fn handle_mcp_connection(
    mut stream: TcpStream,
    expected_auth: &str,
    tools_json: &[Value],
    allowed_names: &HashSet<String>,
    call_tx: &mpsc::Sender<McpToolCall>,
    active_prompt: &AtomicU64,
    accepted_prompt: u64,
) -> Result<()> {
    let (method, headers, body) =
        match tokio::time::timeout(MCP_IO_TIMEOUT, read_http_request(&mut stream)).await {
            Ok(Ok(parsed)) => parsed,
            _ => {
                let _ = write_http_response(&mut stream, "400 Bad Request", None, b"").await;
                return Ok(());
            }
        };

    let mut hosts = headers.iter().filter(|(key, _)| key == "host");
    if !hosts
        .next()
        .is_some_and(|(_, host)| is_loopback_host_header(host))
        || hosts.next().is_some()
    {
        write_http_response(&mut stream, "403 Forbidden", None, b"").await?;
        return Ok(());
    }

    let mut auth = headers.iter().filter(|(key, _)| key == "authorization");
    let auth_ok = auth
        .next()
        .is_some_and(|(_, val)| constant_time_eq(val.as_bytes(), expected_auth.as_bytes()))
        && auth.next().is_none();
    if !auth_ok {
        write_http_response(&mut stream, "401 Unauthorized", None, b"").await?;
        return Ok(());
    }

    if method != "POST" {
        write_http_response(&mut stream, "405 Method Not Allowed", None, b"").await?;
        return Ok(());
    }

    let req: Value = match serde_json::from_slice(&body) {
        Ok(val) => val,
        Err(_) => {
            let err = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32700, "message": "parse error"}
            }))?;
            write_http_response(&mut stream, "200 OK", Some("application/json"), &err).await?;
            return Ok(());
        }
    };

    let req_id = req.get("id").cloned();
    let rpc_method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();

    // JSON-RPC notifications (no `id`) receive 202 Accepted.
    if req_id.is_none() {
        write_http_response(&mut stream, "202 Accepted", None, b"").await?;
        return Ok(());
    }
    let id = req_id.unwrap_or(Value::Null);

    let response_value = match rpc_method {
        "initialize" => {
            let version = req
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or("2025-11-25");
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "dext",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            })
        }
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": tools_json}
        }),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !allowed_names.contains(&name) {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": format!("unknown or unavailable Dext tool: {name}")
                    }
                })
            } else if accepted_prompt == 0
                || active_prompt.load(Ordering::Acquire) != accepted_prompt
            {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "no active Dext prompt for this request"}})
            } else {
                let (reply_tx, reply_rx) = oneshot::channel();
                if call_tx
                    .try_send(McpToolCall {
                        name,
                        arguments,
                        prompt_id: accepted_prompt,
                        reply_tx,
                    })
                    .is_err()
                {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "Dext tool bridge busy or closed"}],
                            "isError": true
                        }
                    })
                } else {
                    match reply_rx.await {
                        Ok(reply) => {
                            let mut content = vec![json!({"type": "text", "text": reply.text})];
                            for (mime_type, b64) in reply.images {
                                content.push(json!({
                                    "type": "image",
                                    "data": b64,
                                    "mimeType": mime_type
                                }));
                            }
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "content": content,
                                    "isError": reply.is_error
                                }
                            })
                        }
                        Err(_) => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": "tool execution interrupted or cancelled"}],
                                "isError": true
                            }
                        }),
                    }
                }
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("method not found: {rpc_method}")}
        }),
    };

    let payload = serde_json::to_vec(&response_value)?;
    write_http_response(&mut stream, "200 OK", Some("application/json"), &payload).await?;
    Ok(())
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    raw: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<String>> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if raw.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            if raw.len().saturating_add(newline_pos) > max_bytes {
                bail!("ACP JSON-RPC line exceeded {max_bytes}-byte cap");
            }
            raw.extend_from_slice(&available[..newline_pos]);
            reader.consume(newline_pos + 1);
            break;
        }
        let chunk_len = available.len();
        if raw.len().saturating_add(chunk_len) > max_bytes {
            bail!("ACP JSON-RPC line exceeded {max_bytes}-byte cap");
        }
        raw.extend_from_slice(available);
        reader.consume(chunk_len);
    }
    if raw.last() == Some(&b'\r') {
        raw.pop();
    }
    let text = std::str::from_utf8(raw)
        .context("ACP stdout line is not valid UTF-8")?
        .to_owned();
    raw.clear();
    Ok(Some(text))
}

pub(crate) fn parse_acp_usage(value: &Value) -> Usage {
    let Some(obj) = value.as_object() else {
        return Usage::default();
    };
    let u = |k: &str| obj.get(k).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input: u("inputTokens"),
        output: u("outputTokens"),
        cache_create: u("cachedWriteTokens"),
        cache_read: u("cachedReadTokens"),
        cost_usd: None,
        unpriced_cost_usd: 0.0,
    }
}

pub(crate) fn map_effort_to_thought_level(
    effort: ThinkingEffort,
    available_levels: &[String],
) -> Option<String> {
    let desired = match effort {
        ThinkingEffort::Off => "off",
        ThinkingEffort::Minimal => "minimal",
        ThinkingEffort::Low => "low",
        ThinkingEffort::Medium => "medium",
        ThinkingEffort::High => "high",
        ThinkingEffort::XHigh | ThinkingEffort::Max => "xhigh",
    };
    if available_levels.is_empty() {
        return Some(desired.to_string());
    }
    if let Some(exact) = available_levels
        .iter()
        .find(|lvl| lvl.eq_ignore_ascii_case(desired))
    {
        return Some(exact.clone());
    }
    let rank = |lvl: &str| -> i32 {
        match lvl.to_ascii_lowercase().as_str() {
            "none" | "off" => 0,
            "minimal" => 1,
            "low" => 2,
            "medium" => 3,
            "high" => 4,
            "xhigh" | "extra" => 5,
            "max" => 6,
            _ => 3,
        }
    };
    let target = rank(desired);
    available_levels
        .iter()
        .min_by_key(|lvl| (rank(lvl) - target).abs())
        .cloned()
}

pub(crate) fn strip_agy_effort_suffix(model: &str) -> (&str, Option<&str>) {
    let trimmed = model.trim();
    for suffix in ["-xhigh", "-high", "-medium", "-low"] {
        if let Some(base) = trimmed.strip_suffix(suffix)
            && !base.is_empty()
        {
            return (base, Some(&suffix[1..]));
        }
    }
    (trimmed, None)
}

fn config_option_values(config_options: &[Value], config_id: &str) -> Vec<String> {
    config_options
        .iter()
        .find(|opt| opt.get("id").and_then(Value::as_str) == Some(config_id))
        .and_then(|opt| opt.get("options"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("value").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn permission_request_targets_dext_mcp(
    params: &Value,
    allowed_tool_names: &HashSet<String>,
) -> bool {
    let Some(tool_call) = params.get("toolCall") else {
        return false;
    };
    if tool_call.get("name").and_then(Value::as_str) != Some("call_mcp_tool") {
        return false;
    }
    let args = tool_call
        .get("args")
        .or_else(|| tool_call.get("rawInput"))
        .and_then(Value::as_object);
    let Some(args) = args else {
        return false;
    };
    let server = args
        .get("ServerName")
        .or_else(|| args.get("serverName"))
        .and_then(Value::as_str);
    let tool = args
        .get("ToolName")
        .or_else(|| args.get("toolName"))
        .and_then(Value::as_str);
    server == Some(AGY_MCP_SERVER_NAME)
        && tool.is_some_and(|name| allowed_tool_names.contains(name))
}

fn permission_outcome(params: &Value, allow: bool) -> Value {
    let desired_kind = if allow { "allow_once" } else { "reject_once" };
    let option_id = params
        .get("options")
        .and_then(Value::as_array)
        .and_then(|options| {
            options.iter().find_map(|option| {
                (option.get("kind").and_then(Value::as_str) == Some(desired_kind))
                    .then(|| option.get("optionId").and_then(Value::as_str))
                    .flatten()
            })
        });
    match option_id {
        Some(id) => json!({"outcome": "selected", "optionId": id}),
        None => json!({"outcome": "cancelled"}),
    }
}

pub(crate) fn build_agy_system_prompt_append(dext_system_stable: &str, has_tools: bool) -> String {
    if !has_tools {
        return dext_system_stable.to_string();
    }
    format!(
        "{dext_system_stable}\n\n\
         ## Dext Host Tool Bridge\n\
         - You are running inside Dext as the backing model via ACP. Dext enforces the workspace sandbox, approvals, previews, and Git recovery checkpoints.\n\
         - Do NOT use any built-in Antigravity file, shell, grep, or search tools (their working directory is an empty isolated directory and non-Dext tool permissions will be denied).\n\
         - For ALL workspace file reads, edits, searches, shell commands, Git operations, HTTP requests, images, and todos, you MUST call the MCP tools provided by the `{AGY_MCP_SERVER_NAME}` server."
    )
}

pub(crate) struct AgySession {
    child: Child,
    _process_tree: ChildProcessTree,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    partial_line: Vec<u8>,
    stderr_tail: Arc<Mutex<String>>,
    stderr_task: tokio::task::JoinHandle<()>,
    mcp_server: Option<McpToolServer>,
    mcp_call_rx: Option<mpsc::Receiver<McpToolCall>>,
    _isolated_cwd: IsolatedDir,
    session_id: String,
    next_rpc_id: u64,
    active_model: String,
    active_thought_level: String,
    config_options: Vec<Value>,
    system_signature: String,
    delivered_history_len: Option<usize>,
}

impl Drop for AgySession {
    fn drop(&mut self) {
        self.stderr_task.abort();
        let _ = self.child.start_kill();
    }
}

impl AgySession {
    pub(crate) async fn start(config: AgyStartConfig) -> Result<Self> {
        let isolated_cwd = IsolatedDir::create()?;
        let (mcp_server, mcp_call_rx) = if config.tools.is_empty() {
            (None, None)
        } else {
            let (server, rx) = McpToolServer::start(config.tools).await?;
            (Some(server), Some(rx))
        };

        let mut cmd = Command::new(&config.binary);
        cmd.args(["acp", "--stdio", "--include-default-customizations=false"])
            .current_dir(isolated_cwd.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        crate::scrub_credentials_from_std_command_unconditionally(cmd.as_std_mut());
        configure_tokio_process_group(&mut cmd);

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "spawn `{} acp --stdio` (ensure `agy` is installed and on PATH, or set DEXT_AGY_PATH)",
                config.binary.display()
            )
        })?;
        let process_tree = ChildProcessTree::for_tokio(&child)
            .context("configure process tree for agy acp child")?;
        let stdin = child.stdin.take().context("capture agy acp stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("capture agy acp stdout")?);
        let stderr = child.stderr.take().context("capture agy acp stderr")?;

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::clone(&stderr_tail);
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0u8; 2048];
            while let Ok(n) = reader.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let text = String::from_utf8_lossy(&chunk[..n]);
                let mut guard = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
                guard.push_str(&text);
                if guard.len() > ACP_STDERR_TAIL_CAP {
                    let drop_bytes = guard.len() - ACP_STDERR_TAIL_CAP;
                    let cut = guard
                        .char_indices()
                        .find(|(idx, _)| *idx >= drop_bytes)
                        .map_or(guard.len(), |(idx, _)| idx);
                    guard.drain(..cut);
                }
            }
        });

        let mut session = Self {
            child,
            _process_tree: process_tree,
            stdin,
            stdout,
            partial_line: Vec::new(),
            stderr_tail,
            stderr_task,
            mcp_server,
            mcp_call_rx,
            _isolated_cwd: isolated_cwd,
            session_id: String::new(),
            next_rpc_id: 1,
            active_model: String::new(),
            active_thought_level: String::new(),
            config_options: Vec::new(),
            system_signature: config.system_signature,
            delivered_history_len: None,
        };

        let init_result = session
            .rpc_call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "dext",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
                config.startup_timeout,
            )
            .await
            .context("agy acp initialize handshake failed")?;
        if init_result["protocolVersion"].as_u64() != Some(1) {
            bail!("agy returned an unsupported ACP protocol version");
        }

        let mcp_servers = match &session.mcp_server {
            Some(server) => vec![server.acp_server_entry()],
            None => Vec::new(),
        };
        let mut session_params = json!({
            "cwd": session._isolated_cwd.path().display().to_string(),
            "mcpServers": mcp_servers,
        });
        if !config.system_prompt_append.trim().is_empty() {
            session_params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": config.system_prompt_append
                    }
                }
            });
        }
        let new_result = session
            .rpc_call("session/new", session_params, config.startup_timeout)
            .await
            .context("agy acp session/new failed (run `agy acp --login` if not authenticated)")?;

        session.session_id = new_result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow!("agy acp session/new returned no sessionId"))?;
        session.config_options = new_result
            .get("configOptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        session
            .configure_model_and_effort(&config.model, config.effort, config.startup_timeout)
            .await?;

        Ok(session)
    }

    pub(crate) fn system_signature(&self) -> &str {
        &self.system_signature
    }

    pub(crate) fn delivered_history_len(&self) -> Option<usize> {
        self.delivered_history_len
    }

    pub(crate) fn mark_history_delivered(&mut self, len: usize) {
        self.delivered_history_len = Some(len);
    }

    fn diagnostic(&self, text: &str) -> String {
        let text = match &self.mcp_server {
            Some(server) => {
                std::borrow::Cow::Owned(text.replace(&server.bearer_token, "[REDACTED]"))
            }
            None => std::borrow::Cow::Borrowed(text),
        };
        crate::privacy::redact_sensitive_text(&text).text
    }

    fn stderr_excerpt(&self) -> String {
        let text = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string();
        self.diagnostic(&text)
    }

    async fn write_rpc(&mut self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        tokio::time::timeout(MCP_IO_TIMEOUT, async {
            self.stdin.write_all(&line).await?;
            self.stdin.flush().await
        })
        .await
        .context("timed out writing agy ACP frame")?
        .context("write JSON-RPC frame to agy acp stdin")
    }

    async fn answer_client_request(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        allow: bool,
    ) -> Result<()> {
        let reply = if method == "session/request_permission" {
            json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": permission_outcome(params, allow)}})
        } else {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unsupported ACP client method"}})
        };
        self.write_rpc(&reply).await
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id = self.next_rpc_id.saturating_add(1);
        id
    }

    async fn rpc_call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.alloc_id();
        self.write_rpc(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await?;

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("agy acp `{method}` timed out after {}s", timeout.as_secs());
            }
            let line = tokio::time::timeout(
                remaining,
                read_bounded_line(&mut self.stdout, &mut self.partial_line, ACP_MAX_LINE_BYTES),
            )
            .await
            .map_err(|_| anyhow!("agy acp `{method}` timed out after {}s", timeout.as_secs()))??;
            let Some(line) = line else {
                let err = self.stderr_excerpt();
                if err.is_empty() {
                    bail!("agy acp exited unexpectedly during `{method}`");
                }
                bail!("agy acp exited during `{method}`: {err}");
            };
            if line.trim().is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                if let Some(id) = msg.get("id") {
                    self.answer_client_request(id.clone(), method, &msg["params"], false)
                        .await?;
                }
                continue;
            }
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = msg.get("error") {
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown ACP error");
                    bail!("agy acp `{method}` error: {}", self.diagnostic(detail));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    pub(crate) async fn configure_model_and_effort(
        &mut self,
        requested_model: &str,
        effort: ThinkingEffort,
        timeout: Duration,
    ) -> Result<()> {
        let model_options = config_option_values(&self.config_options, "model");
        let (base_model, suffixed_effort) = strip_agy_effort_suffix(requested_model);
        let resolved_model = model_options
            .iter()
            .find(|opt| opt.eq_ignore_ascii_case(requested_model))
            .or_else(|| {
                model_options
                    .iter()
                    .find(|opt| opt.eq_ignore_ascii_case(base_model))
            })
            .cloned()
            .unwrap_or_else(|| base_model.to_string());

        if resolved_model != self.active_model {
            let set_res = self
                .rpc_call(
                    "session/set_config_option",
                    json!({
                        "sessionId": self.session_id,
                        "configId": "model",
                        "value": resolved_model
                    }),
                    timeout,
                )
                .await;
            match set_res {
                Ok(result) => {
                    if let Some(opts) = result.get("configOptions").and_then(Value::as_array) {
                        self.config_options = opts.clone();
                    }
                    self.active_model = resolved_model;
                    self.active_thought_level.clear();
                }
                Err(_) => {
                    // Fallback to ACP `session/set_model` for exact suffixed/custom model IDs.
                    self.rpc_call(
                        "session/set_model",
                        json!({
                            "sessionId": self.session_id,
                            "modelId": requested_model.trim()
                        }),
                        timeout,
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "agy rejected model '{}'. Available: {}",
                            requested_model,
                            if model_options.is_empty() {
                                "(run `agy models` to inspect)".to_string()
                            } else {
                                model_options.join(", ")
                            }
                        )
                    })?;
                    self.active_model = requested_model.trim().to_string();
                    self.active_thought_level.clear();
                }
            }
        }

        let thought_options = config_option_values(&self.config_options, "thought_level");
        let desired_level = if let Some(explicit_suffix) = suffixed_effort {
            thought_options
                .iter()
                .find(|lvl| lvl.eq_ignore_ascii_case(explicit_suffix))
                .cloned()
                .or_else(|| map_effort_to_thought_level(effort, &thought_options))
        } else {
            map_effort_to_thought_level(effort, &thought_options)
        };
        if let Some(level) = desired_level
            && level != self.active_thought_level
            && !thought_options.is_empty()
        {
            let result = self
                .rpc_call(
                    "session/set_config_option",
                    json!({
                        "sessionId": self.session_id,
                        "configId": "thought_level",
                        "value": level
                    }),
                    timeout,
                )
                .await
                .context("agy rejected the requested thought level")?;
            if let Some(opts) = result.get("configOptions").and_then(Value::as_array) {
                self.config_options = opts.clone();
            }
            self.active_thought_level = level;
        }
        Ok(())
    }

    pub(crate) async fn send_prompt(&mut self, prompt_text: &str) -> Result<u64> {
        let id = self.alloc_id();
        if let Some(server) = &self.mcp_server {
            server.active_prompt.store(id, Ordering::Release);
        }
        self.write_rpc(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": self.session_id,
                "prompt": [
                    {
                        "type": "text",
                        "text": prompt_text
                    }
                ]
            }
        }))
        .await?;
        Ok(id)
    }

    pub(crate) async fn send_cancel(&mut self) -> Result<()> {
        self.write_rpc(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": self.session_id
            }
        }))
        .await
    }

    pub(crate) async fn cancel_and_drain(&mut self, prompt_id: u64) {
        self.end_prompt();
        let _ = tokio::time::timeout(ACP_CANCEL_DRAIN_TIMEOUT, self.send_cancel()).await;
        let deadline = tokio::time::Instant::now() + ACP_CANCEL_DRAIN_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(
                remaining,
                read_bounded_line(&mut self.stdout, &mut self.partial_line, ACP_MAX_LINE_BYTES),
            )
            .await
            {
                Ok(Ok(Some(line))) => {
                    if let Ok(msg) = serde_json::from_str::<Value>(&line)
                        && msg.get("method").is_none()
                        && msg.get("id").and_then(Value::as_u64) == Some(prompt_id)
                    {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    pub(crate) async fn next_prompt_event(&mut self, prompt_id: u64) -> Result<AgyPromptMessage> {
        loop {
            let line =
                read_bounded_line(&mut self.stdout, &mut self.partial_line, ACP_MAX_LINE_BYTES)
                    .await?;
            let Some(line) = line else {
                let err = self.stderr_excerpt();
                return Ok(AgyPromptMessage::ProcessExited(if err.is_empty() {
                    "agy acp process exited unexpectedly".to_string()
                } else {
                    format!("agy acp exited: {err}")
                }));
            };
            if line.trim().is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                // Yield before writing: the event future can be cancelled by select!.
                if msg.get("id").is_some() {
                    return Ok(AgyPromptMessage::ClientRequest(msg));
                }
                if method == "session/update"
                    && msg.pointer("/params/sessionId").and_then(Value::as_str)
                        == Some(self.session_id.as_str())
                {
                    let Some(update) = msg.pointer("/params/update") else {
                        continue;
                    };
                    let kind = update
                        .get("sessionUpdate")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match kind {
                        "agent_message_chunk" => {
                            if let Some(text) = update
                                .pointer("/content/text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                return Ok(AgyPromptMessage::TextDelta(text.to_string()));
                            }
                        }
                        "agent_thought_chunk" => {
                            if let Some(text) = update
                                .pointer("/content/text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                return Ok(AgyPromptMessage::ThinkingDelta(text.to_string()));
                            }
                        }
                        "usage_update" => {
                            if let Some(size) = update
                                .get("size")
                                .and_then(Value::as_u64)
                                .filter(|&s| s > 0)
                            {
                                return Ok(AgyPromptMessage::ContextWindow(size));
                            }
                        }
                        "config_option_update" => {
                            if let Some(opts) =
                                update.get("configOptions").and_then(Value::as_array)
                            {
                                self.config_options = opts.clone();
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                continue;
            }

            if msg.get("id").and_then(Value::as_u64) == Some(prompt_id) {
                self.end_prompt();
                if let Some(error) = msg.get("error") {
                    let detail = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown ACP prompt error");
                    return Ok(AgyPromptMessage::RpcError(self.diagnostic(detail)));
                }
                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                let stop_reason = result
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                    .ok_or_else(|| anyhow!("agy acp prompt result missing stopReason"))?;
                let stop_reason = Some(stop_reason.to_string());
                let usage = result.get("usage").map(parse_acp_usage).unwrap_or_default();
                return Ok(AgyPromptMessage::PromptDone { stop_reason, usage });
            }
        }
    }

    pub(crate) async fn answer_prompt_request(&mut self, prompt_id: u64, msg: Value) -> Result<()> {
        let params = &msg["params"];
        let allow = self.mcp_server.as_ref().is_some_and(|srv| {
            srv.active_prompt.load(Ordering::Acquire) == prompt_id
                && params["sessionId"].as_str() == Some(self.session_id.as_str())
                && permission_request_targets_dext_mcp(params, &srv.allowed_names)
        });
        self.answer_client_request(
            msg["id"].clone(),
            msg["method"].as_str().unwrap_or_default(),
            params,
            allow,
        )
        .await
    }

    fn end_prompt(&self) {
        if let Some(server) = &self.mcp_server {
            server.active_prompt.store(0, Ordering::Release);
        }
    }

    pub(crate) fn take_mcp_call_rx(&mut self) -> Option<mpsc::Receiver<McpToolCall>> {
        self.mcp_call_rx.take()
    }

    pub(crate) fn restore_mcp_call_rx(&mut self, rx: Option<mpsc::Receiver<McpToolCall>>) {
        self.mcp_call_rx = rx;
    }
}

pub(crate) struct AcpSummaryRequest {
    pub(crate) binary: PathBuf,
    pub(crate) model: String,
    pub(crate) system_prompt: String,
    pub(crate) user_text: String,
    pub(crate) first_byte: Duration,
    pub(crate) idle: Duration,
}

pub(crate) async fn run_acp_summary(
    req: &AcpSummaryRequest,
    cancel: &AtomicBool,
    cancel_notify: &tokio::sync::Notify,
) -> Result<(String, Usage, Option<String>)> {
    if cancel.load(Ordering::SeqCst) {
        bail!("summary cancelled");
    }
    let mut session = AgySession::start(AgyStartConfig {
        binary: req.binary.clone(),
        model: req.model.clone(),
        effort: ThinkingEffort::Low,
        system_prompt_append: req.system_prompt.clone(),
        tools: Vec::new(),
        system_signature: "summary".to_string(),
        startup_timeout: req.first_byte,
    })
    .await?;

    let prompt_id = session.send_prompt(&req.user_text).await?;
    let mut text = String::new();
    let mut deadline = tokio::time::Instant::now() + req.first_byte;
    loop {
        if cancel.load(Ordering::SeqCst) {
            session.cancel_and_drain(prompt_id).await;
            bail!("summary cancelled");
        }
        let next_event = tokio::select! {
            _ = cancel_notify.notified() => {
                session.cancel_and_drain(prompt_id).await;
                bail!("summary cancelled");
            }
            res = tokio::time::timeout_at(deadline, session.next_prompt_event(prompt_id)) => {
                res.map_err(|_| anyhow!("agy acp summary timed out"))??
            }
        };
        match next_event {
            AgyPromptMessage::TextDelta(chunk) => {
                deadline = tokio::time::Instant::now() + req.idle;
                if text.len().saturating_add(chunk.len()) > crate::PROVIDER_JSON_BODY_CAP {
                    bail!("summary stream exceeded byte limit");
                }
                text.push_str(&chunk);
            }
            AgyPromptMessage::ThinkingDelta(_) | AgyPromptMessage::ContextWindow(_) => {
                deadline = tokio::time::Instant::now() + req.idle;
            }
            AgyPromptMessage::ClientRequest(msg) => {
                session.answer_prompt_request(prompt_id, msg).await?
            }
            AgyPromptMessage::PromptDone { stop_reason, usage } => {
                return Ok((text, usage, stop_reason));
            }
            AgyPromptMessage::RpcError(err) => bail!("agy acp summary error: {err}"),
            AgyPromptMessage::ProcessExited(err) => bail!("{err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn loopback_parser_accepts_fixed_and_chunked_frames_and_rejects_ambiguous_framing()
    -> Result<()> {
        async fn parse(frame: &[u8]) -> Result<Vec<u8>> {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let mut client = TcpStream::connect(listener.local_addr()?).await?;
            client.write_all(frame).await?;
            client.shutdown().await?;
            let (mut server, _) = listener.accept().await?;
            Ok(read_http_request(&mut server).await?.2)
        }
        let prefix = b"POST /mcp HTTP/1.1\r\nHost: localhost\r\n";
        for frame in [
            &b"Content-Length: 2\r\n\r\n{}"[..],
            &b"Transfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n"[..],
        ] {
            assert_eq!(parse(&[prefix, frame].concat()).await?, b"{}");
        }
        for frame in [
            &b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}"[..],
            &b"Transfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n{}"[..],
            &b"Transfer-Encoding: chunked\r\n\r\n2\r\n{}xx0\r\n\r\n"[..],
        ] {
            assert!(parse(&[prefix, frame].concat()).await.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn acp_frame_survives_cancellation_during_partial_read() -> Result<()> {
        let (mut writer, source) = tokio::io::duplex(64);
        let mut reader = BufReader::with_capacity(4, source);
        let mut partial = Vec::new();
        writer.write_all(b"first").await?;
        tokio::select! {
            biased;
            _ = read_bounded_line(&mut reader, &mut partial, 32) => panic!("line ended early"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(partial, b"first");
        writer.write_all(b" second\n").await?;
        assert_eq!(
            read_bounded_line(&mut reader, &mut partial, 32)
                .await?
                .as_deref(),
            Some("first second")
        );
        Ok(())
    }

    #[test]
    fn acp_permission_never_fabricates_or_persists_a_grant() {
        let options = json!({"options": [{"kind":"allow_always","optionId":"always"}, {"kind":"reject_always","optionId":"never"}]});
        for allow in [true, false] {
            assert_eq!(
                permission_outcome(&options, allow),
                json!({"outcome":"cancelled"})
            );
        }
    }

    #[test]
    fn parse_acp_usage_maps_disjoint_token_buckets() {
        let usage = parse_acp_usage(&json!({
            "inputTokens": 14823,
            "outputTokens": 361,
            "cachedReadTokens": 16815,
            "cachedWriteTokens": 42,
            "thoughtTokens": 264,
            "totalTokens": 32041
        }));
        assert_eq!(usage.input, 14823);
        assert_eq!(usage.output, 361);
        assert_eq!(usage.cache_read, 16815);
        assert_eq!(usage.cache_create, 42);
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn effort_mapping_clamps_to_available_thought_levels() {
        let three = vec!["low".to_string(), "medium".to_string(), "high".to_string()];
        assert_eq!(
            map_effort_to_thought_level(ThinkingEffort::Off, &three).as_deref(),
            Some("low")
        );
        assert_eq!(
            map_effort_to_thought_level(ThinkingEffort::Max, &three).as_deref(),
            Some("high")
        );
        let four = vec![
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
            "xhigh".to_string(),
        ];
        assert_eq!(
            map_effort_to_thought_level(ThinkingEffort::XHigh, &four).as_deref(),
            Some("xhigh")
        );
    }

    #[test]
    fn permission_filter_allows_only_advertised_dext_mcp_tools() {
        let allowed = HashSet::from(["read_file".to_string(), "bash".to_string()]);
        let valid = json!({
            "toolCall": {
                "name": "call_mcp_tool",
                "args": {"ServerName": "dext", "ToolName": "read_file", "Arguments": {"path": "Cargo.toml"}}
            }
        });
        assert!(permission_request_targets_dext_mcp(&valid, &allowed));

        let other_server = json!({
            "toolCall": {
                "name": "call_mcp_tool",
                "args": {"ServerName": "evil", "ToolName": "read_file"}
            }
        });
        assert!(!permission_request_targets_dext_mcp(
            &other_server,
            &allowed
        ));

        let unadvertised = json!({
            "toolCall": {
                "name": "call_mcp_tool",
                "args": {"ServerName": "dext", "ToolName": "unknown_tool"}
            }
        });
        assert!(!permission_request_targets_dext_mcp(
            &unadvertised,
            &allowed
        ));

        let builtin_agy_tool = json!({
            "toolCall": {
                "name": "run_command",
                "args": {"CommandLine": "rm -rf /"}
            }
        });
        assert!(!permission_request_targets_dext_mcp(
            &builtin_agy_tool,
            &allowed
        ));
    }

    #[test]
    fn loopback_host_validation_blocks_dns_rebinding() {
        assert!(is_loopback_host_header("127.0.0.1:41234"));
        assert!(is_loopback_host_header("localhost:41234"));
        assert!(is_loopback_host_header("[::1]:41234"));
        assert!(!is_loopback_host_header("evil.com:41234"));
        assert!(!is_loopback_host_header("127.0.0.1.evil.com"));
        assert!(!is_loopback_host_header("[::1]invalid"));
        assert!(!is_loopback_host_header("localhost:notaport"));
        assert!(!is_loopback_host_header(""));
    }

    #[tokio::test]
    async fn mcp_tool_server_enforces_auth_host_and_dispatches_tool_calls() -> Result<()> {
        let (server, mut call_rx) = McpToolServer::start(vec![McpToolSpec {
            name: "echo_probe".to_string(),
            description: "Echo probe".to_string(),
            input_schema: json!({"type": "object", "properties": {"msg": {"type": "string"}}}),
        }])
        .await?;

        let client = reqwest::Client::new();

        // Missing auth -> 401
        let unauth = client
            .post(&server.url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await?;
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Wrong token -> 401
        let wrong = client
            .post(&server.url)
            .header("Authorization", "Bearer wrong")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await?;
        assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Valid tools/list -> 200 with advertised tool
        let auth_header = format!("Bearer {}", server.bearer_token);
        let list_resp: Value = client
            .post(&server.url)
            .header("Authorization", &auth_header)
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(list_resp["result"]["tools"][0]["name"], "echo_probe");

        // Unknown tool rejected with JSON-RPC -32602
        let bad_tool: Value = client
            .post(&server.url)
            .header("Authorization", &auth_header)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "not_allowed", "arguments": {}}
            }))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(bad_tool["error"]["code"], -32602);

        server.active_prompt.store(42, Ordering::Release);
        // Valid tools/call round-trip through channel
        let responder = tokio::spawn(async move {
            let call = call_rx.recv().await.expect("receive MCP tool call");
            assert_eq!(call.name, "echo_probe");
            assert_eq!(call.arguments["msg"], "hello");
            let _ = call.reply_tx.send(McpToolReply {
                text: "ECHO:hello".to_string(),
                is_error: false,
                images: Vec::new(),
            });
        });

        let call_resp: Value = client
            .post(&server.url)
            .header("Authorization", &auth_header)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "echo_probe", "arguments": {"msg": "hello"}}
            }))
            .send()
            .await?
            .json()
            .await?;
        responder.await?;
        assert_eq!(call_resp["result"]["content"][0]["text"], "ECHO:hello");
        assert_eq!(call_resp["result"]["isError"], false);

        Ok(())
    }
}

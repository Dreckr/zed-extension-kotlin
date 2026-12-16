//! Authenticated loopback HTTP/1.1 -> LSP bridge (`127.0.0.1:0` + Bearer token).

#![allow(dead_code)]

use serde_json::{json, Value};
use std::{
    collections::{hash_map::RandomState, HashMap},
    fs,
    hash::{BuildHasher, Hasher},
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    dap_relay::{self, DEFAULT_ACCEPT_TIMEOUT},
    decompile::SharedStdin,
    lsp::encode_lsp,
    pending::PendingResponses,
    uri_map::UriMap,
};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(60);
const START_DEBUG_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_ERR_BACKOFF: Duration = Duration::from_millis(10);

struct BridgeContext {
    token: String,
    stdin: SharedStdin,
    pending: Arc<PendingResponses>,
    uri_map: UriMap,
    shutdown: Arc<AtomicBool>,
    rpc_timeout: Duration,
}

pub struct BridgeServer {
    port: u16,
    token: String,
    bridge_file: PathBuf,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<thread::JoinHandle<()>>,
}

impl BridgeServer {
    pub fn start(
        bridge_file: PathBuf,
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        uri_map: UriMap,
    ) -> io::Result<Self> {
        Self::start_with_timeout(bridge_file, stdin, pending, uri_map, DEFAULT_RPC_TIMEOUT)
    }

    pub fn start_with_timeout(
        bridge_file: PathBuf,
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        uri_map: UriMap,
        rpc_timeout: Duration,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        let token = generate_token();

        write_bridge_file_atomic(&bridge_file, port, &token, std::process::id())?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = Arc::new(BridgeContext {
            token: token.clone(),
            stdin,
            pending,
            uri_map,
            shutdown: Arc::clone(&shutdown),
            rpc_timeout,
        });

        let accept_thread = thread::Builder::new()
            .name("kotlin-lsp-http-bridge".to_string())
            .spawn(move || loop {
                if ctx.shutdown.load(Ordering::Acquire) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        if ctx.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        // Accepted sockets on macOS/BSD inherit O_NONBLOCK from a non-blocking listener.
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        let conn_ctx = Arc::clone(&ctx);
                        let _ = thread::Builder::new()
                            .name("kotlin-lsp-http-conn".to_string())
                            .spawn(move || handle_connection(stream, &conn_ctx));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => {
                        if ctx.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(ACCEPT_ERR_BACKOFF);
                    }
                }
            })?;

        Ok(Self {
            port,
            token,
            bridge_file,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        remove_bridge_file_if_owned(&self.bridge_file, std::process::id());
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;

    #[cfg(unix)]
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            filled = true;
        }
    }

    if !filled {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let instant = Instant::now();
        let pid = std::process::id() as u64;
        let mut h1 = RandomState::new().build_hasher();
        h1.write_u64(pid);
        h1.write_u128(now);
        let a = h1.finish();

        let mut h2 = RandomState::new().build_hasher();
        h2.write_u64(a);
        h2.write_u64(instant.elapsed().as_nanos() as u64);
        let b = h2.finish();

        bytes[..8].copy_from_slice(&a.to_le_bytes());
        bytes[8..].copy_from_slice(&b.to_le_bytes());
    }

    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn write_bridge_file_atomic(path: &Path, port: u16, token: &str, pid: u32) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let payload = json!({
        "port": port,
        "token": token,
        "pid": pid
    })
    .to_string();

    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{pid}"));
    let tmp_path = PathBuf::from(tmp_name);

    let _ = fs::remove_file(&tmp_path);

    let write_res: io::Result<()> = (|| {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)?
        };
        #[cfg(not(unix))]
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;

        file.write_all(payload.as_bytes())?;
        file.flush()?;
        drop(file);

        if let Err(err) = fs::rename(&tmp_path, path) {
            #[cfg(windows)]
            {
                let _ = fs::remove_file(path);
                fs::rename(&tmp_path, path).map_err(|_| err)?;
            }
            #[cfg(not(windows))]
            {
                return Err(err);
            }
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn remove_bridge_file_if_owned(path: &Path, expected_pid: u32) {
    let Ok(contents) = fs::read_to_string(path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(&contents) else {
        return;
    };
    if val.get("pid").and_then(Value::as_u64) == Some(expected_pid as u64) {
        let _ = fs::remove_file(path);
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn send_json_response(stream: &mut TcpStream, status: u16, reason: &str, body: &Value) {
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn handle_connection(mut stream: TcpStream, ctx: &BridgeContext) {
    let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));

    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            if pos + 4 > MAX_HEADER_BYTES {
                send_json_response(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    &json!({"error": "HTTP headers exceed limit"}),
                );
                return;
            }
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            send_json_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                &json!({"error": "HTTP headers exceed limit"}),
            );
            return;
        }
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_json_response(
            &mut stream,
            400,
            "Bad Request",
            &json!({"error": "Empty HTTP request"}),
        );
        return;
    };

    let mut req_parts = request_line.split_whitespace();
    let (Some(method), Some(raw_target)) = (req_parts.next(), req_parts.next()) else {
        send_json_response(
            &mut stream,
            400,
            "Bad Request",
            &json!({"error": "Malformed HTTP request line"}),
        );
        return;
    };
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut headers = HashMap::new();
    let mut conflicting_content_length = false;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let value = val.trim().to_string();
            if key == "content-length" {
                if let Some(prev) = headers.get(&key) {
                    if prev != &value {
                        conflicting_content_length = true;
                    }
                }
            }
            headers.insert(key, value);
        }
    }

    // Authenticate before processing method/body
    let expected_auth = format!("Bearer {}", ctx.token);
    let authorized = headers
        .get("authorization")
        .is_some_and(|v| constant_time_eq(v.as_bytes(), expected_auth.as_bytes()));
    if !authorized {
        send_json_response(
            &mut stream,
            401,
            "Unauthorized",
            &json!({"error": "Unauthorized"}),
        );
        return;
    }

    if method != "POST" {
        send_json_response(
            &mut stream,
            405,
            "Method Not Allowed",
            &json!({"error": "Only POST is supported"}),
        );
        return;
    }

    if path != "/execute-command" && path != "/start-debug-session" {
        send_json_response(
            &mut stream,
            404,
            "Not Found",
            &json!({"error": format!("Unknown endpoint: {path}")}),
        );
        return;
    }

    if headers
        .get("transfer-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        send_json_response(
            &mut stream,
            400,
            "Bad Request",
            &json!({"error": "Unsupported Transfer-Encoding header"}),
        );
        return;
    }

    if conflicting_content_length {
        send_json_response(
            &mut stream,
            400,
            "Bad Request",
            &json!({"error": "Conflicting Content-Length headers"}),
        );
        return;
    }

    let content_length = match headers.get("content-length") {
        None => 0usize,
        Some(raw_len) => match raw_len.parse::<usize>() {
            Ok(n) if n <= MAX_BODY_BYTES => n,
            Ok(_) => {
                send_json_response(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    &json!({"error": "Request body exceeds limit"}),
                );
                return;
            }
            Err(_) => {
                send_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"error": "Invalid Content-Length header"}),
                );
                return;
            }
        },
    };

    if headers
        .get("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        if stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() || stream.flush().is_err() {
            return;
        }
    }

    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(tmp.len());
        match stream.read(&mut tmp[..to_read]) {
            Ok(0) => {
                send_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"error": "Truncated HTTP request body"}),
                );
                return;
            }
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(err)
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::TimedOut =>
            {
                send_json_response(
                    &mut stream,
                    408,
                    "Request Timeout",
                    &json!({"error": "Timed out reading HTTP request body"}),
                );
                return;
            }
            Err(_) => return,
        }
    }

    match path {
        "/execute-command" => handle_execute_command(&mut stream, &body, ctx),
        "/start-debug-session" => handle_start_debug_session(&mut stream, ctx),
        _ => unreachable!(),
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn handle_execute_command(stream: &mut TcpStream, body: &[u8], ctx: &BridgeContext) {
    let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
        send_json_response(
            stream,
            400,
            "Bad Request",
            &json!({"error": "Invalid JSON body"}),
        );
        return;
    };
    let Some(command) = parsed.get("command").and_then(Value::as_str) else {
        send_json_response(
            stream,
            400,
            "Bad Request",
            &json!({"error": "Missing string field 'command'"}),
        );
        return;
    };
    let arguments = match parsed.get("arguments") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => {
            send_json_response(
                stream,
                400,
                "Bad Request",
                &json!({"error": "Field 'arguments' must be an array"}),
            );
            return;
        }
    };

    match send_lsp_execute_command(ctx, command, arguments, ctx.rpc_timeout) {
        Ok(result) => send_json_response(stream, 200, "OK", &json!({"result": result})),
        Err(err) => send_json_response(stream, 502, "Bad Gateway", &json!({"error": err})),
    }
}

fn handle_start_debug_session(stream: &mut TcpStream, ctx: &BridgeContext) {
    let timeout = START_DEBUG_RPC_TIMEOUT.min(ctx.rpc_timeout);
    let result = match send_lsp_execute_command(ctx, "start_debug_server", Vec::new(), timeout) {
        Ok(r) => r,
        Err(err) => {
            send_json_response(stream, 502, "Bad Gateway", &json!({"error": err}));
            return;
        }
    };

    let Some(real_port) = extract_port(&result) else {
        send_json_response(
            stream,
            502,
            "Bad Gateway",
            &json!({"error": format!("start_debug_server returned unexpected payload: {result}")}),
        );
        return;
    };

    let decompiler = dap_relay::DapDecompiler::new(Arc::clone(&ctx.stdin), Arc::clone(&ctx.pending));
    match dap_relay::spawn_one_shot_relay(
        real_port,
        ctx.uri_map.clone(),
        Some(decompiler),
        Arc::clone(&ctx.shutdown),
        DEFAULT_ACCEPT_TIMEOUT,
    ) {
        Ok(relay_port) => send_json_response(stream, 200, "OK", &json!({"port": relay_port})),
        Err(err) => send_json_response(
            stream,
            502,
            "Bad Gateway",
            &json!({"error": format!("Failed to start DAP relay: {err}")}),
        ),
    }
}

fn extract_port(result: &Value) -> Option<u16> {
    let raw = result
        .as_u64()
        .or_else(|| result.get("port").and_then(Value::as_u64))?;
    if raw == 0 || raw > u16::MAX as u64 {
        return None;
    }
    Some(raw as u16)
}

fn send_lsp_execute_command(
    ctx: &BridgeContext,
    command: &str,
    arguments: Vec<Value>,
    timeout: Duration,
) -> Result<Value, String> {
    let (proxy_id, rx) = ctx.pending.register();
    if ctx.shutdown.load(Ordering::Acquire) {
        ctx.pending.remove(&proxy_id);
        return Err("kotlin-lsp-proxy is shutting down".to_string());
    }

    let req = encode_lsp(&json!({
        "jsonrpc": "2.0",
        "id": proxy_id,
        "method": "workspace/executeCommand",
        "params": {
            "command": command,
            "arguments": arguments
        }
    }));

    if let Err(err) = crate::write_shared_stdin(&ctx.stdin, req.as_bytes()) {
        ctx.pending.remove(&proxy_id);
        return Err(format!("Failed to forward command to kotlin-lsp: {err}"));
    }

    match rx.recv_timeout(timeout) {
        Ok(resp) => {
            if let Some(err) = resp.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("LSP command failed");
                Err(msg.to_string())
            } else {
                Ok(resp.get("result").cloned().unwrap_or(Value::Null))
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            ctx.pending.remove(&proxy_id);
            let cancel = encode_lsp(&json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": {"id": proxy_id}
            }));
            let _ = crate::write_shared_stdin(&ctx.stdin, cancel.as_bytes());
            Err(format!("LSP command '{command}' timed out"))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            ctx.pending.remove(&proxy_id);
            Err("kotlin-lsp connection closed".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dap_relay::INTELLIJ_JVM_ADAPTER_ID;
    use crate::lsp::{encode_lsp, parse_lsp_content, write_raw, LspReader};
    use serde_json::{json, Value};
    use std::{
        io::{BufReader, Cursor, Read, Write},
        net::{TcpListener, TcpStream},
        sync::{mpsc, Mutex},
        thread,
    };

    struct CaptureWriter {
        tx: mpsc::Sender<Vec<u8>>,
    }

    impl Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let _ = self.tx.send(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn read_all_lsp(bytes: &[u8]) -> Vec<Value> {
        let mut reader = LspReader::new(Cursor::new(bytes));
        let mut out = Vec::new();
        while let Ok(Some(raw)) = reader.read_message() {
            if let Some(v) = parse_lsp_content(&raw) {
                out.push(v);
            }
        }
        out
    }

    fn raw_http(port: u16, req: &str) -> (u16, String, Value) {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = sock.write_all(req.as_bytes());
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match sock.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset && !raw.is_empty() => break,
                Err(e) => panic!("raw_http read failed: {e}"),
            }
        }
        let text = String::from_utf8(raw).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let json_body: Value = serde_json::from_str(body).unwrap();
        (status, head.to_string(), json_body)
    }

    #[test]
    fn rejects_missing_or_invalid_auth_wrong_method_unknown_path_bad_json_and_chunked() {
        let dir = std::env::temp_dir().join(format!("kotlin-bridge-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bridge_file = dir.join("bridge.json");

        let (tx, _rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let uri_map = UriMap::new(dir.join("kotlin-lsp-sources"));
        let server = BridgeServer::start(bridge_file.clone(), stdin, pending, uri_map).unwrap();
        let port = server.port();
        let token = server.token().to_string();

        let (s, h, b) = raw_http(
            port,
            "POST /execute-command HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert_eq!(s, 401);
        assert!(h.to_ascii_lowercase().contains("connection: close"));
        assert!(b.get("error").is_some());

        let (s, _, b) = raw_http(
            port,
            "POST /execute-command HTTP/1.1\r\nAuthorization: Bearer wrong\r\nContent-Length: 2\r\n\r\n{}",
        );
        assert_eq!(s, 401);
        assert!(b.get("error").is_some());

        let (s, _, b) = raw_http(
            port,
            &format!("GET /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(s, 405);
        assert!(b.get("error").is_some());

        let (s, _, b) = raw_http(
            port,
            &format!("POST /nope HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"),
        );
        assert_eq!(s, 404);
        assert!(b.get("error").is_some());

        let (s, _, b) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 4\r\n\r\n{{bad"),
        );
        assert_eq!(s, 400);
        assert!(b.get("error").is_some());

        let (s, _, b) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
        );
        assert!(s == 400 || s == 411, "got status {s}");
        assert!(b.get("error").is_some());

        server.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handles_execute_command_expect_100_continue_and_lowercase_headers() {
        let dir = std::env::temp_dir().join(format!("kotlin-bridge-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bridge_file = dir.join("bridge.json");

        let (tx, rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let uri_map = UriMap::new(dir.join("kotlin-lsp-sources"));
        let server = BridgeServer::start_with_timeout(
            bridge_file,
            stdin,
            Arc::clone(&pending),
            uri_map,
            Duration::from_secs(3),
        )
        .unwrap();
        let port = server.port();
        let token = server.token().to_string();

        let pending_bg = Arc::clone(&pending);
        let srv = thread::spawn(move || {
            let chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let msgs = read_all_lsp(&chunk);
            assert_eq!(msgs[0]["method"], "workspace/executeCommand");
            assert_eq!(msgs[0]["params"]["command"], "intellij.build");
            let id = msgs[0]["id"].as_str().unwrap().to_string();
            pending_bg.complete(
                &id,
                json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}}),
            );
        });

        let body = r#"{"command":"intellij.build","arguments":[]}"#;
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "POST /execute-command HTTP/1.1\r\nhost: 127.0.0.1\r\nauthorization: Bearer {token}\r\nexpect: 100-continue\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).unwrap();

        let mut cont = [0u8; 25];
        sock.read_exact(&mut cont).unwrap();
        assert_eq!(&cont, b"HTTP/1.1 100 Continue\r\n\r\n");

        sock.write_all(body.as_bytes()).unwrap();
        let mut resp_bytes = Vec::new();
        sock.read_to_end(&mut resp_bytes).unwrap();
        let resp_text = String::from_utf8(resp_bytes).unwrap();
        assert!(resp_text.starts_with("HTTP/1.1 200 OK\r\n"));
        let (_, resp_body) = resp_text.split_once("\r\n\r\n").unwrap();
        let v: Value = serde_json::from_str(resp_body).unwrap();
        assert_eq!(v["result"], json!({"ok": true}));

        srv.join().unwrap();
        server.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn starts_debug_session_and_relays_live_dap_initialize() {
        let dir = std::env::temp_dir().join(format!("kotlin-bridge-dap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bridge_file = dir.join("bridge.json");

        let mock_dap = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mock_dap_port = mock_dap.local_addr().unwrap().port();
        let dap_thread = thread::spawn(move || {
            let (mut sock, _) = mock_dap.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = LspReader::new(BufReader::new(sock.try_clone().unwrap()));
            let raw = reader.read_message().unwrap().unwrap();
            let req = parse_lsp_content(&raw).unwrap();
            assert_eq!(req["arguments"]["adapterID"], INTELLIJ_JVM_ADAPTER_ID);
            let reply = encode_lsp(
                &json!({"seq": 1, "request_seq": 1, "type": "response", "success": true, "command": "initialize"}),
            );
            write_raw(&mut sock, reply.as_bytes()).unwrap();
        });

        let (tx, rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let uri_map = UriMap::new(dir.join("kotlin-lsp-sources"));
        let server = BridgeServer::start_with_timeout(
            bridge_file,
            stdin,
            Arc::clone(&pending),
            uri_map,
            Duration::from_secs(3),
        )
        .unwrap();
        let port = server.port();
        let token = server.token().to_string();

        let pending_bg = Arc::clone(&pending);
        let lsp_thread = thread::spawn(move || {
            let chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let msgs = read_all_lsp(&chunk);
            assert_eq!(msgs[0]["params"]["command"], "start_debug_server");
            let id = msgs[0]["id"].as_str().unwrap().to_string();
            pending_bg.complete(
                &id,
                json!({"jsonrpc": "2.0", "id": id, "result": mock_dap_port}),
            );
        });

        let (status, _, body) = raw_http(
            port,
            &format!("POST /start-debug-session HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"),
        );
        assert_eq!(status, 200);
        let relay_port = body["port"].as_u64().unwrap() as u16;
        assert_ne!(relay_port, mock_dap_port);

        let mut client = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let init = encode_lsp(&json!({
            "seq": 1,
            "type": "request",
            "command": "initialize",
            "arguments": {"adapterID": "Kotlin"}
        }));
        write_raw(&mut client, init.as_bytes()).unwrap();
        let mut reader = LspReader::new(BufReader::new(client));
        let resp = parse_lsp_content(&reader.read_message().unwrap().unwrap()).unwrap();
        assert_eq!(resp["success"], true);

        lsp_thread.join().unwrap();
        dap_thread.join().unwrap();
        server.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_bridge_file_atomically_and_only_removes_matching_pid_on_shutdown() {
        let dir = std::env::temp_dir().join(format!("kotlin-bridge-pid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bridge_file = dir.join("nested").join("bridge.json");

        let (tx, _rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let uri_map = UriMap::new(dir.join("kotlin-lsp-sources"));

        let server1 = BridgeServer::start(
            bridge_file.clone(),
            Arc::clone(&stdin),
            Arc::clone(&pending),
            uri_map.clone(),
        )
        .unwrap();
        let data: Value =
            serde_json::from_str(&std::fs::read_to_string(&bridge_file).unwrap()).unwrap();
        assert_eq!(data["port"], server1.port());
        assert_eq!(data["token"], server1.token());
        assert_eq!(server1.token().len(), 32);
        assert_eq!(data["pid"], std::process::id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&bridge_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        server1.shutdown();
        assert!(!bridge_file.exists());

        let server2 = BridgeServer::start(bridge_file.clone(), stdin.clone(), pending.clone(), uri_map.clone()).unwrap();
        std::fs::write(
            &bridge_file,
            r#"{"port":9999,"token":"newer","pid":99999999}"#,
        )
        .unwrap();
        server2.shutdown();
        assert!(bridge_file.exists());

        // Drop cleans up bridge file automatically without calling shutdown()
        {
            let _server3 = BridgeServer::start(bridge_file.clone(), stdin, pending, uri_map).unwrap();
            assert!(bridge_file.exists());
        }
        assert!(!bridge_file.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_header_body_limits_validation_and_lsp_error_timeout_disconnect() {
        let dir = std::env::temp_dir().join(format!("kotlin-bridge-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bridge_file = dir.join("bridge.json");

        let (tx, rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let uri_map = UriMap::new(dir.join("kotlin-lsp-sources"));
        let server = BridgeServer::start_with_timeout(
            bridge_file,
            Arc::clone(&stdin),
            Arc::clone(&pending),
            uri_map,
            Duration::from_millis(120),
        )
        .unwrap();
        let port = server.port();
        let token = server.token().to_string();

        // 431 oversized headers
        let huge_hdr = "X-Pad: ".to_string() + &"a".repeat(MAX_HEADER_BYTES + 64);
        let (s, _, b) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\n{huge_hdr}\r\n\r\n"),
        );
        assert_eq!(s, 431);
        assert!(b.get("error").is_some());

        // 413 oversized Content-Length
        let (s, _, b) = raw_http(
            port,
            &format!(
                "POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY_BYTES + 1
            ),
        );
        assert_eq!(s, 413);
        assert!(b.get("error").is_some());

        // 400 invalid Content-Length
        let (s, _, _) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: abc\r\n\r\n"),
        );
        assert_eq!(s, 400);

        // 400 conflicting duplicate Content-Length
        let (s, _, _) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{{}}"),
        );
        assert_eq!(s, 400);

        // 400 non-identity Transfer-Encoding
        let (s, _, _) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nTransfer-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{{}}"),
        );
        assert_eq!(s, 400);

        // 400 missing 'command'
        let (s, _, _) = raw_http(
            port,
            &format!("POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"),
        );
        assert_eq!(s, 400);

        // 400 non-array 'arguments'
        let bad_args = r#"{"command":"x","arguments":"not-an-array"}"#;
        let (s, _, b) = raw_http(
            port,
            &format!(
                "POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{bad_args}",
                bad_args.len()
            ),
        );
        assert_eq!(s, 400);
        assert!(b["error"].as_str().unwrap().contains("array"));

        // 400 truncated body (client shuts down write half early)
        {
            let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = format!(
                "POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 50\r\n\r\n{{\"command\":\"x\""
            );
            sock.write_all(req.as_bytes()).unwrap();
            sock.shutdown(std::net::Shutdown::Write).unwrap();
            let mut raw = Vec::new();
            sock.read_to_end(&mut raw).unwrap();
            let text = String::from_utf8(raw).unwrap();
            assert!(text.starts_with("HTTP/1.1 400 "));
        }

        // 502 on LSP JSON-RPC error
        let pending_err = Arc::clone(&pending);
        let body_ok = r#"{"command":"intellij.build"}"#;
        let req_ok = format!(
            "POST /execute-command HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_ok}",
            body_ok.len()
        );
        let err_thread = thread::spawn(move || {
            let chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let msgs = read_all_lsp(&chunk);
            let id = msgs[0]["id"].as_str().unwrap().to_string();
            pending_err.complete(
                &id,
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": "boom"}}),
            );
            // Next call: let it time out and verify $/cancelRequest is emitted
            let req_chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let req_msgs = read_all_lsp(&req_chunk);
            let timeout_id = req_msgs[0]["id"].as_str().unwrap().to_string();
            let cancel_chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let cancel_msgs = read_all_lsp(&cancel_chunk);
            assert_eq!(cancel_msgs[0]["method"], "$/cancelRequest");
            assert_eq!(cancel_msgs[0]["params"]["id"], timeout_id);
            // Third call: start_debug_server returns {"port": 44444}
            let dbg_chunk1 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let dbg_id1 = read_all_lsp(&dbg_chunk1)[0]["id"].as_str().unwrap().to_string();
            pending_err.complete(
                &dbg_id1,
                json!({"jsonrpc": "2.0", "id": dbg_id1, "result": {"port": 44444}}),
            );
            // Fourth call: start_debug_server returns invalid port 0 -> 502
            let dbg_chunk2 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let dbg_id2 = read_all_lsp(&dbg_chunk2)[0]["id"].as_str().unwrap().to_string();
            pending_err.complete(
                &dbg_id2,
                json!({"jsonrpc": "2.0", "id": dbg_id2, "result": 0}),
            );
            // Fifth call: clear simulates LSP disconnect -> 502
            let disc_chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let _ = read_all_lsp(&disc_chunk);
            pending_err.clear();
        });

        let (s, _, b) = raw_http(port, &req_ok);
        assert_eq!(s, 502);
        assert_eq!(b["error"], "boom");

        let (s, _, b) = raw_http(port, &req_ok);
        assert_eq!(s, 502);
        assert!(b["error"].as_str().unwrap().contains("timed out"));

        let dbg_req = format!(
            "POST /start-debug-session HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        let (s, _, b) = raw_http(port, &dbg_req);
        assert_eq!(s, 200);
        assert!(b["port"].as_u64().unwrap() > 0);

        let (s, _, b) = raw_http(port, &dbg_req);
        assert_eq!(s, 502);
        assert!(b.get("error").is_some());

        let (s, _, b) = raw_http(port, &req_ok);
        assert_eq!(s, 502);
        assert!(b["error"].as_str().unwrap().contains("closed"));

        err_thread.join().unwrap();
        server.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

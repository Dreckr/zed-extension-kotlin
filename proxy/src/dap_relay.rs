//! One-shot DAP TCP relay rewriting `adapterID` -> `"intellij_jvm"` and library source paths.

#![allow(dead_code)]

use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{self, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    decompile::SharedStdin,
    lsp::{contains_subslice, encode_lsp, parse_lsp_content, write_raw, LspReader},
    monorepo::{find_enclosing_subproject, has_root_build_system, WorkspaceRoot},
    pending::PendingResponses,
    resolve::{parse_decompile_result, resolve_uri_sync, SyncResolve},
    test_runner::{TestDebugProcess, TestLaunchSpec, DEFAULT_TEST_READY_TIMEOUT},
    uri_map::{file_uri_to_path, path_to_file_uri, UriMap},
};

pub const INTELLIJ_JVM_ADAPTER_ID: &str = "intellij_jvm";
pub const DEFAULT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_DECOMPILE_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_DAP_DECOMPILES_PER_STACK: usize = 8;
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub struct DapDecompiler {
    stdin: SharedStdin,
    pending: Arc<PendingResponses>,
    timeout: Duration,
}

impl DapDecompiler {
    pub fn new(stdin: SharedStdin, pending: Arc<PendingResponses>) -> Self {
        Self::with_timeout(stdin, pending, DEFAULT_DECOMPILE_TIMEOUT)
    }

    pub fn with_timeout(
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        timeout: Duration,
    ) -> Self {
        Self {
            stdin,
            pending,
            timeout,
        }
    }

    pub fn decompile_to_local_path(&self, uri: &str, uri_map: &UriMap) -> Option<String> {
        if let Some(cached_uri) = uri_map.lookup_cached_decompiled(uri) {
            return file_uri_to_path(&cached_uri).map(|p| p.to_string_lossy().into_owned());
        }

        let (proxy_id, rx) = self.pending.register();
        let req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": proxy_id,
            "method": "workspace/executeCommand",
            "params": {
                "command": "decompile",
                "arguments": [uri]
            }
        }));
        if crate::write_shared_stdin(&self.stdin, req.as_bytes()).is_err() {
            self.pending.remove(&proxy_id);
            return None;
        }

        match rx.recv_timeout(self.timeout) {
            Ok(resp) => {
                let (code, language) = parse_decompile_result(&resp)?;
                let file_uri =
                    uri_map.register_decompiled(uri, &code, language.as_deref())?;
                file_uri_to_path(&file_uri).map(|p| p.to_string_lossy().into_owned())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.remove(&proxy_id);
                let cancel = encode_lsp(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancelRequest",
                    "params": {"id": proxy_id}
                }));
                let _ = crate::write_shared_stdin(&self.stdin, cancel.as_bytes());
                None
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.pending.remove(&proxy_id);
                None
            }
        }
    }
}

pub fn spawn_one_shot_relay(
    target_port: u16,
    uri_map: UriMap,
    decompiler: Option<DapDecompiler>,
    shutdown: Arc<AtomicBool>,
    accept_timeout: Duration,
) -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let relay_port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    thread::Builder::new()
        .name("kotlin-lsp-dap-relay".to_string())
        .spawn(move || {
            run_one_shot_relay(
                listener,
                target_port,
                uri_map,
                decompiler,
                shutdown,
                accept_timeout,
            );
        })?;

    Ok(relay_port)
}

fn run_one_shot_relay(
    listener: TcpListener,
    target_port: u16,
    uri_map: UriMap,
    decompiler: Option<DapDecompiler>,
    shutdown: Arc<AtomicBool>,
    accept_timeout: Duration,
) {
    let deadline = Instant::now() + accept_timeout;
    let client = loop {
        if shutdown.load(Ordering::Acquire) || Instant::now() >= deadline {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(_) => return,
        }
    };

    // Accepted sockets on macOS/BSD inherit O_NONBLOCK from a non-blocking listener.
    if client.set_nonblocking(false).is_err() {
        return;
    }
    let _ = client.set_nodelay(true);

    let Ok(server) = TcpStream::connect(("127.0.0.1", target_port)) else {
        let _ = client.shutdown(Shutdown::Both);
        return;
    };
    let _ = server.set_nodelay(true);

    let Ok(client_read) = client.try_clone() else {
        return;
    };
    let Ok(client_write_raw) = client.try_clone() else {
        return;
    };
    let client_write = Arc::new(Mutex::new(client_write_raw));
    let Ok(server_read) = server.try_clone() else {
        return;
    };
    let Ok(mut server_write) = server.try_clone() else {
        return;
    };

    let uri_map_c2s = uri_map.clone();
    let client_for_s2c_shutdown = client.try_clone().ok();
    let server_for_c2s_shutdown = server.try_clone().ok();
    let client_write_c2s = Arc::clone(&client_write);
    let client_write_s2c = Arc::clone(&client_write);
    let shutdown_c2s = Arc::clone(&shutdown);
    let test_launch_seq = Arc::new(AtomicI64::new(-1));
    let test_launch_seq_c2s = Arc::clone(&test_launch_seq);
    let test_launch_seq_s2c = Arc::clone(&test_launch_seq);
    let active_test_proc: Arc<Mutex<Option<TestDebugProcess>>> = Arc::new(Mutex::new(None));
    let active_test_proc_c2s = Arc::clone(&active_test_proc);

    let c2s = thread::Builder::new()
        .name("kotlin-lsp-dap-c2s".to_string())
        .spawn(move || {
            let mut reader = LspReader::new(BufReader::new(client_read));
            let mut clean_eof = false;
            loop {
                match reader.read_message() {
                    Ok(Some(raw)) => {
                        if let Some(test_action) = maybe_handle_test_mode_launch(
                            &raw,
                            &client_write_c2s,
                            &shutdown_c2s,
                            &active_test_proc_c2s,
                            &test_launch_seq_c2s,
                        ) {
                            let res = match test_action {
                                TestLaunchAction::ForwardAttach(msg) => {
                                    let encoded = encode_lsp(&msg);
                                    write_raw(&mut server_write, encoded.as_bytes())
                                }
                                TestLaunchAction::ReplyError(err_resp) => {
                                    let encoded = encode_lsp(&err_resp);
                                    if let Ok(mut cw) = client_write_c2s.lock() {
                                        write_raw(&mut *cw, encoded.as_bytes())
                                    } else {
                                        Ok(())
                                    }
                                }
                            };
                            if res.is_err() {
                                break;
                            }
                            continue;
                        }

                        let res = match rewrite_dap_client_message(&raw, &uri_map_c2s) {
                            Some(msg) => {
                                let encoded = encode_lsp(&msg);
                                write_raw(&mut server_write, encoded.as_bytes())
                            }
                            None => write_raw(&mut server_write, &raw),
                        };
                        if res.is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        clean_eof = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if clean_eof {
                if let Some(s) = server_for_c2s_shutdown {
                    let _ = s.shutdown(Shutdown::Write);
                }
            } else {
                if let Some(s) = server_for_c2s_shutdown {
                    let _ = s.shutdown(Shutdown::Both);
                }
                let _ = client.shutdown(Shutdown::Both);
            }
        });

    let s2c = thread::Builder::new()
        .name("kotlin-lsp-dap-s2c".to_string())
        .spawn(move || {
            let mut reader = LspReader::new(BufReader::new(server_read));
            while let Ok(Some(raw)) = reader.read_message() {
                let pending_test_seq = test_launch_seq_s2c.load(Ordering::Acquire);
                let maybe_seq = (pending_test_seq >= 0).then_some(pending_test_seq);
                let (rewritten, matched_test_seq) = rewrite_dap_server_message_full(
                    &raw,
                    &uri_map,
                    decompiler.as_ref(),
                    maybe_seq,
                );
                if matched_test_seq {
                    test_launch_seq_s2c.store(-1, Ordering::Release);
                }
                let res = if let Ok(mut cw) = client_write_s2c.lock() {
                    match rewritten {
                        Some(msg) => {
                            let encoded = encode_lsp(&msg);
                            write_raw(&mut *cw, encoded.as_bytes())
                        }
                        None => write_raw(&mut *cw, &raw),
                    }
                } else {
                    break;
                };
                if res.is_err() {
                    break;
                }
            }
            if let Some(c) = client_for_s2c_shutdown {
                let _ = c.shutdown(Shutdown::Both);
            }
            let _ = server.shutdown(Shutdown::Both);
        });

    if let Ok(h) = c2s {
        let _ = h.join();
    }
    if let Ok(h) = s2c {
        let _ = h.join();
    }
    // Guarantee child Gradle/Maven test process and temp init script are cleaned up on session exit.
    drop(
        active_test_proc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(),
    );
}

enum TestLaunchAction {
    ForwardAttach(Value),
    ReplyError(Value),
}

fn maybe_handle_test_mode_launch(
    raw: &[u8],
    client_write: &Arc<Mutex<TcpStream>>,
    shutdown: &Arc<AtomicBool>,
    active_test_proc: &Arc<Mutex<Option<TestDebugProcess>>>,
    test_launch_seq: &Arc<AtomicI64>,
) -> Option<TestLaunchAction> {
    if !contains_subslice(raw, b"\"launch\"") || !contains_subslice(raw, b"\"testMode\"") {
        return None;
    }
    let msg = parse_lsp_content(raw)?;
    if msg.get("type").and_then(Value::as_str) != Some("request")
        || msg.get("command").and_then(Value::as_str) != Some("launch")
    {
        return None;
    }
    let args = msg.get("arguments").and_then(Value::as_object)?;
    if args.get("testMode").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);

    let spec = match TestLaunchSpec::from_dap_arguments(args) {
        Ok(s) => s,
        Err(err) => return Some(TestLaunchAction::ReplyError(dap_launch_error(seq, &err))),
    };

    // Drop any previous test process before starting a new one.
    drop(
        active_test_proc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(),
    );

    match TestDebugProcess::start(
        &spec,
        Arc::clone(client_write),
        Arc::clone(shutdown),
        DEFAULT_TEST_READY_TIMEOUT,
    ) {
        Ok(proc) => {
            let port = proc.port();
            *active_test_proc
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(proc);
            test_launch_seq.store(seq, Ordering::Release);
            Some(TestLaunchAction::ForwardAttach(json!({
                "seq": seq,
                "type": "request",
                "command": "attach",
                "arguments": {
                    "port": port,
                    "hostName": "127.0.0.1"
                }
            })))
        }
        Err(err) => Some(TestLaunchAction::ReplyError(dap_launch_error(seq, &err))),
    }
}

fn dap_launch_error(request_seq: i64, message: &str) -> Value {
    json!({
        "seq": 0,
        "type": "response",
        "request_seq": request_seq,
        "success": false,
        "command": "launch",
        "message": message
    })
}

pub fn rewrite_dap_client_message(raw: &[u8], uri_map: &UriMap) -> Option<Value> {
    let maybe_init = contains_subslice(raw, b"\"initialize\"");
    let maybe_launch = contains_subslice(raw, b"\"launch\"");
    let maybe_cached = contains_subslice(raw, uri_map.cache_marker().as_bytes());
    if !maybe_init && !maybe_launch && !maybe_cached {
        return None;
    }

    let mut msg = parse_lsp_content(raw)?;
    if msg.get("type").and_then(Value::as_str) != Some("request") {
        return None;
    }

    match msg.get("command").and_then(Value::as_str) {
        Some("initialize") => {
            let args = msg.get_mut("arguments").and_then(Value::as_object_mut)?;
            if args.get("adapterID").and_then(Value::as_str) == Some(INTELLIJ_JVM_ADAPTER_ID) {
                return None;
            }
            args.insert(
                "adapterID".to_string(),
                Value::String(INTELLIJ_JVM_ADAPTER_ID.to_string()),
            );
            Some(msg)
        }
        Some("launch") => {
            let args = msg.get_mut("arguments").and_then(Value::as_object_mut)?;
            if args.get("testMode").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let mut modified = false;

            let file_opt = args
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains('$'))
                .map(str::to_owned);

            let disk_path = file_opt.as_ref().map(|file| {
                if Path::new(file).is_absolute() {
                    PathBuf::from(file)
                } else if let Some(cwd) = args
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Path::new(cwd).join(file)
                } else {
                    PathBuf::from(file)
                }
            });

            let has_main_class = args
                .get("mainClass")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_main_class {
                if let (Some(file), Some(dp)) = (&file_opt, &disk_path) {
                    if let Ok(source) = std::fs::read_to_string(dp) {
                        if let Some(main_class) = derive_kotlin_main_class(file, &source) {
                            args.insert("mainClass".to_string(), Value::String(main_class));
                            modified = true;
                        }
                    }
                }
            }

            // In monorepos where `cwd` is the monorepo root (no root build system), default `cwd`
            // to the enclosing Gradle/Maven subproject root for `file`.
            if let Some(dp) = &disk_path {
                let current_cwd = args
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let subproject_root = match &current_cwd {
                    Some(cwd_path) if !has_root_build_system(cwd_path) => {
                        let ws = WorkspaceRoot::from_path(cwd_path.clone());
                        find_enclosing_subproject(dp, &[ws]).map(|p| p.root)
                    }
                    None => crate::test_runner::resolve_test_project(dp).map(|p| p.root),
                    _ => None,
                };
                if let Some(sub_root) = subproject_root {
                    args.insert(
                        "cwd".to_string(),
                        Value::String(sub_root.to_string_lossy().into_owned()),
                    );
                    modified = true;
                }
            }

            modified.then_some(msg)
        }
        Some("setBreakpoints") => {
            let source = msg
                .pointer_mut("/arguments/source")
                .and_then(Value::as_object_mut)?;
            let path = source.get("path").and_then(Value::as_str)?;
            let file_uri = if path
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
            {
                path.to_string()
            } else {
                path_to_file_uri(Path::new(path))
            };
            let original = uri_map.lookup_original_uri(&file_uri)?;
            source.insert("path".to_string(), Value::String(original));
            Some(msg)
        }
        _ => None,
    }
}

pub fn rewrite_dap_server_message(raw: &[u8], uri_map: &UriMap) -> Option<Value> {
    rewrite_dap_server_message_full(raw, uri_map, None, None).0
}

pub fn rewrite_dap_server_message_full(
    raw: &[u8],
    uri_map: &UriMap,
    decompiler: Option<&DapDecompiler>,
    test_launch_seq: Option<i64>,
) -> (Option<Value>, bool) {
    let maybe_test_attach =
        test_launch_seq.is_some() && contains_subslice(raw, b"\"attach\"");
    let maybe_stack_or_neg = contains_subslice(raw, b"\"stackTrace\"")
        || contains_subslice(raw, b":-")
        || contains_subslice(raw, b": -");
    let maybe_uri = contains_subslice_ignore_ascii_case(raw, b"file://")
        || contains_subslice_ignore_ascii_case(raw, b"jar:")
        || contains_subslice_ignore_ascii_case(raw, b"jrt:")
        || contains_subslice_ignore_ascii_case(raw, b".jar!/")
        || contains_subslice_ignore_ascii_case(raw, b".zip!/");
    if !maybe_uri && !maybe_test_attach && !maybe_stack_or_neg {
        return (None, false);
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return (None, false);
    };
    let Some(msg_type) = msg.get("type").and_then(Value::as_str).map(str::to_owned) else {
        return (None, false);
    };
    let mut rewritten = false;
    let mut matched_test_seq = false;

    if msg_type == "response" {
        if let Some(expected_seq) = test_launch_seq {
            if msg.get("request_seq").and_then(Value::as_i64) == Some(expected_seq)
                && msg.get("command").and_then(Value::as_str) == Some("attach")
            {
                if let Some(obj) = msg.as_object_mut() {
                    obj.insert("command".to_string(), Value::String("launch".to_string()));
                    rewritten = true;
                    matched_test_seq = true;
                }
            }
        }
    }

    match msg_type.as_str() {
        "response" => match msg.get("command").and_then(Value::as_str) {
            Some("stackTrace") => {
                if let Some(frames) = msg
                    .pointer_mut("/body/stackFrames")
                    .and_then(Value::as_array_mut)
                {
                    let mut decompile_budget = MAX_DAP_DECOMPILES_PER_STACK;
                    let mut attempted: HashMap<String, Option<String>> = HashMap::new();
                    for frame in frames {
                        if let Some(frame_obj) = frame.as_object_mut() {
                            rewritten |= sanitize_dap_stack_frame(frame_obj);
                            if let Some(source) =
                                frame_obj.get_mut("source").and_then(Value::as_object_mut)
                            {
                                rewritten |= rewrite_dap_source_object_with_decompiler(
                                    source,
                                    uri_map,
                                    decompiler,
                                    &mut decompile_budget,
                                    &mut attempted,
                                );
                            }
                        }
                    }
                }
            }
            Some("scopes") => {
                if let Some(scopes) = msg
                    .pointer_mut("/body/scopes")
                    .and_then(Value::as_array_mut)
                {
                    for scope in scopes {
                        if let Some(scope_obj) = scope.as_object_mut() {
                            rewritten |= clamp_negative_u64_fields(
                                scope_obj,
                                &[
                                    "variablesReference",
                                    "namedVariables",
                                    "indexedVariables",
                                    "line",
                                    "column",
                                    "endLine",
                                    "endColumn",
                                ],
                            );
                            if let Some(source) =
                                scope_obj.get_mut("source").and_then(Value::as_object_mut)
                            {
                                rewritten |= rewrite_dap_source_object(source, uri_map);
                            }
                        }
                    }
                }
            }
            Some("setBreakpoints" | "setFunctionBreakpoints" | "setExceptionBreakpoints") => {
                if let Some(bps) = msg
                    .pointer_mut("/body/breakpoints")
                    .and_then(Value::as_array_mut)
                {
                    for bp in bps {
                        if let Some(bp_obj) = bp.as_object_mut() {
                            rewritten |= clamp_negative_u64_fields(
                                bp_obj,
                                &["id", "line", "column", "endLine", "endColumn"],
                            );
                            if let Some(source) =
                                bp_obj.get_mut("source").and_then(Value::as_object_mut)
                            {
                                rewritten |= rewrite_dap_source_object(source, uri_map);
                            }
                        }
                    }
                }
            }
            Some("locations") => {
                if let Some(source) = msg.pointer_mut("/body/source").and_then(Value::as_object_mut)
                {
                    rewritten |= rewrite_dap_source_object(source, uri_map);
                }
            }
            Some("loadedSources") => {
                if let Some(sources) = msg
                    .pointer_mut("/body/sources")
                    .and_then(Value::as_array_mut)
                {
                    for source in sources.iter_mut().filter_map(Value::as_object_mut) {
                        rewritten |= rewrite_dap_source_object(source, uri_map);
                    }
                }
            }
            _ => {}
        },
        "event" => match msg.get("event").and_then(Value::as_str) {
            Some("breakpoint") => {
                if let Some(bp_obj) = msg
                    .pointer_mut("/body/breakpoint")
                    .and_then(Value::as_object_mut)
                {
                    rewritten |= clamp_negative_u64_fields(
                        bp_obj,
                        &["id", "line", "column", "endLine", "endColumn"],
                    );
                    if let Some(source) = bp_obj.get_mut("source").and_then(Value::as_object_mut) {
                        rewritten |= rewrite_dap_source_object(source, uri_map);
                    }
                }
            }
            Some("output" | "loadedSource") => {
                if let Some(body_obj) = msg.get_mut("body").and_then(Value::as_object_mut) {
                    rewritten |= clamp_negative_u64_fields(
                        body_obj,
                        &["line", "column", "variablesReference"],
                    );
                    if let Some(source) = body_obj.get_mut("source").and_then(Value::as_object_mut)
                    {
                        rewritten |= rewrite_dap_source_object(source, uri_map);
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }

    (rewritten.then_some(msg), matched_test_seq)
}

fn file_uri_to_local_path(raw: &str) -> Option<String> {
    file_uri_to_path(raw).map(|p| p.to_string_lossy().into_owned())
}

/// IntelliJ's `DapStackFramesManagerKt.captionEntry` negates stack frame IDs (`-id`, e.g. `-1`)
/// for async/coroutine stack caption frames (`presentationHint: "label"`), which causes Zed's
/// Rust DAP client (`id: u64`) to fail deserialization with `invalid value: integer -1, expected u64`.
/// Remap negative frame IDs into a non-colliding positive `i32`/`u64` range and clamp negative
/// line/column values to `0`.
fn sanitize_dap_stack_frame(frame: &mut serde_json::Map<String, Value>) -> bool {
    let mut changed = false;
    if let Some(id) = frame.get("id").and_then(Value::as_i64) {
        if id < 0 {
            let remapped = 1_000_000_000u64
                .saturating_add(id.unsigned_abs())
                .min(i32::MAX as u64);
            frame.insert("id".to_string(), json!(remapped));
            changed = true;
        }
    }
    changed |= clamp_negative_u64_fields(frame, &["line", "column", "endLine", "endColumn"]);
    changed
}

fn clamp_negative_u64_fields(obj: &mut serde_json::Map<String, Value>, keys: &[&str]) -> bool {
    let mut changed = false;
    for &key in keys {
        if let Some(v) = obj.get(key).and_then(Value::as_i64) {
            if v < 0 {
                obj.insert(key.to_string(), json!(0u64));
                changed = true;
            }
        }
    }
    changed
}

fn rewrite_dap_source_object(
    source: &mut serde_json::Map<String, Value>,
    uri_map: &UriMap,
) -> bool {
    let mut budget = 0;
    let mut attempted = HashMap::new();
    rewrite_dap_source_object_with_decompiler(source, uri_map, None, &mut budget, &mut attempted)
}

fn rewrite_dap_source_object_with_decompiler(
    source: &mut serde_json::Map<String, Value>,
    uri_map: &UriMap,
    decompiler: Option<&DapDecompiler>,
    decompile_budget: &mut usize,
    attempted: &mut HashMap<String, Option<String>>,
) -> bool {
    let Some(path) = source.get("path").and_then(Value::as_str).map(str::to_owned) else {
        return false;
    };
    if let Some(local_path) = file_uri_to_local_path(&path) {
        source.insert("path".to_string(), Value::String(local_path));
        return true;
    }
    match resolve_uri_sync(&path, uri_map) {
        SyncResolve::Resolved(file_uri) => {
            if let Some(local_path) = file_uri_to_path(&file_uri) {
                source.insert(
                    "path".to_string(),
                    Value::String(local_path.to_string_lossy().into_owned()),
                );
                source.remove("sourceReference");
                return true;
            }
        }
        SyncResolve::NeedsDecompile => {
            let local_opt = if let Some(prev) = attempted.get(&path) {
                prev.clone()
            } else if let Some(cached_uri) = uri_map.lookup_cached_decompiled(&path) {
                let p = file_uri_to_path(&cached_uri).map(|pb| pb.to_string_lossy().into_owned());
                attempted.insert(path.clone(), p.clone());
                p
            } else if let Some(dec) = decompiler {
                if *decompile_budget > 0 {
                    *decompile_budget -= 1;
                    let res = dec.decompile_to_local_path(&path, uri_map);
                    attempted.insert(path.clone(), res.clone());
                    res
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(local_path) = local_opt {
                source.insert("path".to_string(), Value::String(local_path));
                source.remove("sourceReference");
                return true;
            }
        }
        SyncResolve::Unchanged => {}
    }
    false
}

fn contains_subslice_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn strip_kotlin_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
    let mut in_raw_string = false;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;

    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                if block_depth == 0 {
                    out.push(' ');
                }
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if in_raw_string {
            if i + 2 < bytes.len()
                && bytes[i] == b'"'
                && bytes[i + 1] == b'"'
                && bytes[i + 2] == b'"'
            {
                // Trailing extra quotes belong to the raw string body until the final """
                if i + 3 < bytes.len() && bytes[i + 3] == b'"' {
                    out.push('"');
                    i += 1;
                } else {
                    out.push_str("\"\"\"");
                    in_raw_string = false;
                    i += 3;
                }
            } else {
                let ch = source[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }
        if in_string {
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if in_char {
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_char = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            in_line_comment = true;
            i += 2;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'"'
            && bytes[i + 1] == b'"'
            && bytes[i + 2] == b'"'
        {
            in_raw_string = true;
            out.push_str("\"\"\"");
            i += 3;
        } else {
            let ch = source[i..].chars().next().unwrap();
            if ch == '"' {
                in_string = true;
            } else if ch == '\'' {
                in_char = true;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_top_level_decl_start(trimmed: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "import",
        "fun",
        "class",
        "interface",
        "object",
        "enum",
        "sealed",
        "data",
        "value",
        "typealias",
        "val",
        "var",
        "abstract",
        "open",
        "internal",
        "private",
        "public",
        "protected",
        "inline",
        "expect",
        "actual",
        "suspend",
        "const",
        "external",
        "annotation",
    ];
    KEYWORDS.iter().any(|kw| {
        trimmed.strip_prefix(kw).is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with(|c: char| c.is_whitespace() || c == '<' || c == '(')
        })
    })
}

fn update_raw_string_state(line: &str, mut in_raw_string: bool) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_raw_string {
            if i + 2 < bytes.len()
                && bytes[i] == b'"'
                && bytes[i + 1] == b'"'
                && bytes[i + 2] == b'"'
            {
                if i + 3 < bytes.len() && bytes[i + 3] == b'"' {
                    i += 1;
                } else {
                    in_raw_string = false;
                    i += 3;
                }
            } else {
                i += 1;
            }
        } else if in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'"'
            && bytes[i + 1] == b'"'
            && bytes[i + 2] == b'"'
        {
            in_raw_string = true;
            i += 3;
        } else if bytes[i] == b'"' {
            in_string = true;
            i += 1;
        } else {
            i += 1;
        }
    }
    in_raw_string
}

fn extract_package_name(clean_source: &str) -> Option<String> {
    let mut in_raw_string = false;
    for line in clean_source.lines() {
        if !in_raw_string {
            let trimmed = line.trim();
            if let Some(rest) = trimmed
                .strip_prefix("package ")
                .or_else(|| trimmed.strip_prefix("package\t"))
            {
                let raw = rest
                    .trim_start()
                    .split([' ', '\t', ';', '\r'])
                    .next()
                    .unwrap_or("")
                    .replace('`', "");
                if !raw.is_empty() {
                    return Some(raw);
                }
            } else if is_top_level_decl_start(trimmed) {
                break;
            }
        }
        in_raw_string = update_raw_string_state(line, in_raw_string);
    }
    None
}

fn parse_jvm_name_arg(after_ann: &str) -> Option<String> {
    let after_open = after_ann.trim_start().strip_prefix('(')?.trim_start();
    let after_named = if let Some(rest) = after_open.strip_prefix("name") {
        let rest_ws = rest.trim_start();
        if let Some(after_eq) = rest_ws.strip_prefix('=') {
            after_eq.trim_start()
        } else {
            after_open
        }
    } else {
        after_open
    };
    let after_quote = after_named.strip_prefix('"')?;
    let end_quote = after_quote.find('"')?;
    let name = after_quote[..end_quote].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn extract_jvm_name_from_bracket_list(list: &str) -> Option<String> {
    let bytes = list.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        let prev_boundary = i == 0
            || !list[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
        if prev_boundary {
            let slice = &list[i..];
            if let Some(after_ann) = slice
                .strip_prefix("kotlin.jvm.JvmName")
                .or_else(|| slice.strip_prefix("JvmName"))
            {
                if let Some(name) = parse_jvm_name_arg(after_ann) {
                    return Some(name);
                }
            }
        }
        i += 1;
    }
    None
}

fn find_matching_bracket(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' => depth += 1,
            b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn extract_file_jvm_name(clean_source: &str) -> Option<String> {
    let mut preamble_end = clean_source.len();
    let mut offset = 0usize;
    let mut in_raw_string = false;
    for line in clean_source.split_inclusive('\n') {
        if !in_raw_string {
            let trimmed = line.trim();
            if trimmed.starts_with("package ")
                || trimmed.starts_with("package\t")
                || is_top_level_decl_start(trimmed)
            {
                preamble_end = offset;
                break;
            }
        }
        in_raw_string = update_raw_string_state(line, in_raw_string);
        offset += line.len();
    }

    let preamble = &clean_source[..preamble_end];
    let mut search_from = 0usize;
    while let Some(rel_idx) = preamble[search_from..].find("@file:") {
        let after_start = search_from + rel_idx + "@file:".len();
        let after_file = preamble[after_start..].trim_start();
        if let Some(inside_open) = after_file.strip_prefix('[') {
            if let Some(end_bracket) = find_matching_bracket(inside_open) {
                if let Some(name) = extract_jvm_name_from_bracket_list(&inside_open[..end_bracket])
                {
                    return Some(name);
                }
            }
        } else if let Some(after_ann) = after_file
            .strip_prefix("kotlin.jvm.JvmName")
            .or_else(|| after_file.strip_prefix("JvmName"))
        {
            if let Some(name) = parse_jvm_name_arg(after_ann) {
                return Some(name);
            }
        }
        search_from = after_start;
    }
    None
}

fn kotlin_file_facade_name(file_path: &str) -> Option<String> {
    let file_name = file_path.rsplit(['/', '\\']).next()?;
    let stem = file_name
        .strip_suffix(".kt")
        .or_else(|| file_name.strip_suffix(".kts"))
        .unwrap_or(file_name);
    if stem.is_empty() {
        return None;
    }

    let mut sanitized = String::with_capacity(stem.len() + 3);
    let mut chars = stem.chars();
    if let Some(first) = chars.next() {
        if first.is_numeric() {
            sanitized.push('_');
            sanitized.push(first);
        } else if first.is_alphabetic() || first == '_' || first == '$' {
            for up in first.to_uppercase() {
                sanitized.push(up);
            }
        } else {
            sanitized.push('_');
        }
    }
    for ch in chars {
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    sanitized.push_str("Kt");
    Some(sanitized)
}

#[derive(Debug, PartialEq, Eq)]
enum KotlinToken {
    LBrace,
    RBrace,
    LParen,
    RParen,
    At,
    Dot,
    Ident(String),
    Other,
}

fn tokenize_kotlin_code(clean_source: &str) -> Vec<KotlinToken> {
    let bytes = clean_source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < bytes.len() {
        if i + 2 < bytes.len() && bytes[i] == b'"' && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
            i += 3;
            while i < bytes.len() {
                if i + 2 < bytes.len()
                    && bytes[i] == b'"'
                    && bytes[i + 1] == b'"'
                    && bytes[i + 2] == b'"'
                {
                    if i + 3 < bytes.len() && bytes[i + 3] == b'"' {
                        i += 1;
                    } else {
                        i += 3;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            tokens.push(KotlinToken::Other);
            continue;
        }
        if bytes[i] == b'"' {
            i += 1;
            let mut esc = false;
            while i < bytes.len() {
                if esc {
                    esc = false;
                } else if bytes[i] == b'\\' {
                    esc = true;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(KotlinToken::Other);
            continue;
        }
        if bytes[i] == b'\'' {
            i += 1;
            let mut esc = false;
            while i < bytes.len() {
                if esc {
                    esc = false;
                } else if bytes[i] == b'\\' {
                    esc = true;
                } else if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(KotlinToken::Other);
            continue;
        }
        if bytes[i] == b'`' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' {
                i += 1;
            }
            let ident = clean_source[start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            tokens.push(KotlinToken::Ident(ident));
            continue;
        }

        let ch = clean_source[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        match ch {
            '{' => {
                tokens.push(KotlinToken::LBrace);
                i += 1;
            }
            '}' => {
                tokens.push(KotlinToken::RBrace);
                i += 1;
            }
            '(' => {
                tokens.push(KotlinToken::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(KotlinToken::RParen);
                i += 1;
            }
            '@' => {
                tokens.push(KotlinToken::At);
                i += 1;
            }
            '.' => {
                tokens.push(KotlinToken::Dot);
                i += 1;
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                i += c.len_utf8();
                while i < bytes.len() {
                    let next = clean_source[i..].chars().next().unwrap();
                    if next.is_alphanumeric() || next == '_' {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
                tokens.push(KotlinToken::Ident(clean_source[start..i].to_string()));
            }
            _ => {
                tokens.push(KotlinToken::Other);
                i += ch.len_utf8();
            }
        }
    }
    tokens
}

fn detect_jvm_static_main_owner(clean_source: &str) -> Option<String> {
    let tokens = tokenize_kotlin_code(clean_source);
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut pending_top: Option<(String, bool)> = None;
    let mut current_top: Option<(String, bool)> = None;
    let mut pending_companion = false;
    let mut in_companion = false;
    let mut saw_jvm_static = false;
    let mut jvm_static_owner: Option<String> = None;

    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            KotlinToken::LParen => {
                paren_depth += 1;
                i += 1;
            }
            KotlinToken::RParen => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            KotlinToken::LBrace => {
                if brace_depth == 0 {
                    current_top = pending_top.take();
                } else if brace_depth == 1 && pending_companion {
                    in_companion = true;
                    pending_companion = false;
                }
                brace_depth += 1;
                saw_jvm_static = false;
                i += 1;
            }
            KotlinToken::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                if brace_depth < 2 {
                    in_companion = false;
                    pending_companion = false;
                }
                if brace_depth == 0 {
                    current_top = None;
                    pending_top = None;
                }
                saw_jvm_static = false;
                i += 1;
            }
            KotlinToken::At if paren_depth == 0 => {
                let is_simple = matches!(
                    tokens.get(i + 1),
                    Some(KotlinToken::Ident(name)) if name == "JvmStatic"
                );
                let is_fqn = matches!(
                    (
                        tokens.get(i + 1),
                        tokens.get(i + 2),
                        tokens.get(i + 3),
                        tokens.get(i + 4),
                        tokens.get(i + 5)
                    ),
                    (
                        Some(KotlinToken::Ident(a)),
                        Some(KotlinToken::Dot),
                        Some(KotlinToken::Ident(b)),
                        Some(KotlinToken::Dot),
                        Some(KotlinToken::Ident(c)),
                    ) if a == "kotlin" && b == "jvm" && c == "JvmStatic"
                );
                if is_simple {
                    saw_jvm_static = true;
                    i += 2;
                } else if is_fqn {
                    saw_jvm_static = true;
                    i += 6;
                } else {
                    i += 1;
                }
            }
            KotlinToken::Ident(word) if paren_depth == 0 => {
                if brace_depth == 0 && (word == "class" || word == "object") {
                    let preceded_by_other =
                        i > 0 && matches!(tokens.get(i - 1), Some(KotlinToken::Other | KotlinToken::Dot));
                    if !preceded_by_other {
                        if let Some(KotlinToken::Ident(name)) = tokens.get(i + 1) {
                            if !matches!(
                                name.as_str(),
                                "val" | "var" | "fun" | "class" | "object" | "interface" | "typealias" | "package" | "import"
                            ) {
                                pending_top = Some((name.clone(), word == "object"));
                                i += 2;
                                continue;
                            }
                        }
                    }
                } else if brace_depth == 1
                    && word == "companion"
                    && matches!(tokens.get(i + 1), Some(KotlinToken::Ident(n)) if n == "object")
                {
                    if matches!(current_top, Some((_, false))) {
                        pending_companion = true;
                    }
                    i += 2;
                    continue;
                } else if word == "fun"
                    && matches!(tokens.get(i + 1), Some(KotlinToken::Ident(n)) if n == "main")
                    && matches!(tokens.get(i + 2), Some(KotlinToken::LParen))
                {
                    if brace_depth == 0 {
                        return None;
                    }
                    if saw_jvm_static && jvm_static_owner.is_none() {
                        match (&current_top, brace_depth, in_companion) {
                            (Some((name, true)), 1, _) => {
                                jvm_static_owner = Some(name.clone());
                            }
                            (Some((name, false)), 2, true) => {
                                jvm_static_owner = Some(name.clone());
                            }
                            _ => {}
                        }
                    }
                    saw_jvm_static = false;
                    if brace_depth == 1 {
                        pending_companion = false;
                    }
                    i += 3;
                    continue;
                } else if matches!(
                    word.as_str(),
                    "val" | "var" | "class" | "interface" | "object" | "typealias" | "fun"
                ) {
                    saw_jvm_static = false;
                    if brace_depth == 0 {
                        pending_top = None;
                    } else if brace_depth == 1 {
                        pending_companion = false;
                    }
                }
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    jvm_static_owner
}

pub fn derive_kotlin_main_class(file_path: &str, source: &str) -> Option<String> {
    let clean = strip_kotlin_comments(source);
    let pkg = extract_package_name(&clean);
    let class_name = detect_jvm_static_main_owner(&clean)
        .or_else(|| extract_file_jvm_name(&clean))
        .or_else(|| kotlin_file_facade_name(file_path))?;
    Some(match pkg {
        Some(p) => format!("{p}.{class_name}"),
        None => class_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::{encode_lsp, parse_lsp_content, write_raw, LspReader};
    use crate::uri_map::file_uri_to_path;
    use serde_json::json;
    use std::{
        io::{BufReader, Write},
        net::{TcpListener, TcpStream},
        path::{Path, PathBuf},
        sync::atomic::Ordering,
        thread,
    };
    use zip::write::SimpleFileOptions;

    fn fixture_jar(dir: &Path) -> PathBuf {
        let zip_path = dir.join("stdlib-sources.jar");
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut w = zip::ZipWriter::new(file);
        w.start_file("kotlin/Boolean.kt", SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"public expect class Boolean").unwrap();
        w.start_file("kotlin/Binary.class", SimpleFileOptions::default())
            .unwrap();
        w.write_all(&[0xCA, 0xFE, 0xBA, 0xBE]).unwrap();
        w.finish().unwrap();
        zip_path
    }

    fn cleanup_dir(dir: &Path) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    cleanup_dir(&path);
                } else if let Ok(meta) = std::fs::metadata(&path) {
                    let mut perms = meta.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(&path, perms);
                }
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rewrites_initialize_adapter_id_and_set_breakpoints_cached_paths() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-client-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let jar_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let cached_uri = map
            .extract_and_register(&jar_uri, &jar.to_string_lossy(), "kotlin/Boolean.kt")
            .unwrap();
        let cached_path = file_uri_to_path(&cached_uri)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        // initialize: Kotlin -> intellij_jvm
        let init_raw = encode_lsp(&json!({
            "seq": 1,
            "type": "request",
            "command": "initialize",
            "arguments": {"adapterID": "Kotlin", "linesStartAt1": true}
        }));
        let rewritten = rewrite_dap_client_message(init_raw.as_bytes(), &map).unwrap();
        assert_eq!(rewritten["arguments"]["adapterID"], INTELLIJ_JVM_ADAPTER_ID);

        // setBreakpoints with raw filesystem path -> original jar:// URI
        let bp_raw = encode_lsp(&json!({
            "seq": 2,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {"source": {"path": cached_path}, "breakpoints": [{"line": 1}]}
        }));
        let bp_rewritten = rewrite_dap_client_message(bp_raw.as_bytes(), &map).unwrap();
        assert_eq!(bp_rewritten["arguments"]["source"]["path"], jar_uri);

        // setBreakpoints with already-file:// URI -> original jar:// URI (no double file:// prefix)
        let bp_uri_raw = encode_lsp(&json!({
            "seq": 3,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {"source": {"path": cached_uri}, "breakpoints": [{"line": 1}]}
        }));
        let bp_uri_rewritten = rewrite_dap_client_message(bp_uri_raw.as_bytes(), &map).unwrap();
        assert_eq!(bp_uri_rewritten["arguments"]["source"]["path"], jar_uri);

        // Workspace setBreakpoints stays untouched (None)
        let ws_bp = encode_lsp(&json!({
            "seq": 4,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {"source": {"path": "/workspace/Main.kt"}, "breakpoints": [{"line": 1}]}
        }));
        assert!(rewrite_dap_client_message(ws_bp.as_bytes(), &map).is_none());

        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_stack_trace_archive_paths_and_clears_source_reference() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-server-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let src_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let bin_uri = format!("jar://{}!/kotlin/Binary.class", jar.to_string_lossy());

        let st_raw = encode_lsp(&json!({
            "seq": 10,
            "request_seq": 5,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [
                    {
                        "id": 1,
                        "name": "Boolean.<init>",
                        "source": {"name": "Boolean.kt", "path": src_uri, "sourceReference": 42}
                    },
                    {
                        "id": 2,
                        "name": "Binary.run",
                        "source": {"name": "Binary.class", "path": bin_uri, "sourceReference": 7}
                    }
                ]
            }
        }));

        let rewritten = rewrite_dap_server_message(st_raw.as_bytes(), &map).unwrap();
        let frame0 = &rewritten["body"]["stackFrames"][0]["source"];
        let resolved_path = frame0["path"].as_str().unwrap();
        assert!(!resolved_path.starts_with("jar://"));
        assert!(!resolved_path.starts_with("file://"));
        assert!(Path::new(resolved_path).is_file());
        assert!(frame0.get("sourceReference").is_none());

        // NeedsDecompile frame preserves both path and sourceReference
        let frame1 = &rewritten["body"]["stackFrames"][1]["source"];
        assert_eq!(frame1["path"], bin_uri);
        assert_eq!(frame1["sourceReference"], 7);

        cleanup_dir(&root);
    }

    #[test]
    fn relays_live_tcp_session_end_to_end_and_exits_on_shutdown() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-tcp-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let src_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());

        let mock_server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let server_port = mock_server.local_addr().unwrap().port();
        let src_uri_bg = src_uri.clone();
        let srv_handle = thread::spawn(move || {
            let (mut sock, _) = mock_server.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = LspReader::new(BufReader::new(sock.try_clone().unwrap()));
            let raw = reader.read_message().unwrap().unwrap();
            let req = parse_lsp_content(&raw).unwrap();
            assert_eq!(req["command"], "initialize");
            assert_eq!(req["arguments"]["adapterID"], INTELLIJ_JVM_ADAPTER_ID);

            let resp = encode_lsp(&json!({
                "seq": 1,
                "request_seq": 1,
                "type": "response",
                "success": true,
                "command": "stackTrace",
                "body": {
                    "stackFrames": [
                        {"id": 1, "name": "f", "source": {"path": src_uri_bg, "sourceReference": 9}}
                    ]
                }
            }));
            write_raw(&mut sock, resp.as_bytes()).unwrap();
        });

        let shutdown = Arc::new(AtomicBool::new(false));
        let relay_port = spawn_one_shot_relay(
            server_port,
            map.clone(),
            None,
            Arc::clone(&shutdown),
            Duration::from_secs(5),
        )
        .unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let init_req = encode_lsp(&json!({
            "seq": 1,
            "type": "request",
            "command": "initialize",
            "arguments": {"adapterID": "Kotlin"}
        }));
        write_raw(&mut client, init_req.as_bytes()).unwrap();

        let mut client_reader = LspReader::new(BufReader::new(client));
        let resp_raw = client_reader.read_message().unwrap().unwrap();
        let resp = parse_lsp_content(&resp_raw).unwrap();
        let path = resp["body"]["stackFrames"][0]["source"]["path"]
            .as_str()
            .unwrap();
        assert!(Path::new(path).is_file());
        assert!(resp["body"]["stackFrames"][0]["source"]
            .get("sourceReference")
            .is_none());

        srv_handle.join().unwrap();

        // Already-shutdown relay exits promptly and closes its listener
        shutdown.store(true, Ordering::Release);
        let dead_port = spawn_one_shot_relay(
            server_port,
            map.clone(),
            None,
            shutdown,
            Duration::from_secs(5),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(120));
        assert!(TcpStream::connect(("127.0.0.1", dead_port)).is_err());

        // Short accept_timeout closes its listener when no client connects
        let timeout_shutdown = Arc::new(AtomicBool::new(false));
        let timed_out_port = spawn_one_shot_relay(
            server_port,
            map,
            None,
            timeout_shutdown,
            Duration::from_millis(60),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(180));
        assert!(TcpStream::connect(("127.0.0.1", timed_out_port)).is_err());

        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_launch_missing_main_class_from_file_and_handles_edge_cases() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-launch-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        let kt_file = root.join("1app.kt");
        std::fs::write(
            &kt_file,
            "@file:Suppress(\"unused\")\n@file:JvmName(\"CustomMain\")\npackage com.example\nval raw = \"\"\"\npackage fake.pkg\n\"\"\"\nfun main() {}\n",
        )
        .unwrap();

        let launch_raw = encode_lsp(&json!({
            "seq": 2,
            "type": "request",
            "command": "launch",
            "arguments": {"file": kt_file.to_string_lossy(), "args": ["--hi"]}
        }));
        let rewritten = rewrite_dap_client_message(launch_raw.as_bytes(), &map).unwrap();
        assert_eq!(rewritten["arguments"]["mainClass"], "com.example.CustomMain");
        assert_eq!(rewritten["arguments"]["args"], json!(["--hi"]));

        // Relative file resolved against cwd
        let plain_file = root.join("1plain.kt");
        std::fs::write(&plain_file, "fun main() {}\n").unwrap();
        let rel_launch = encode_lsp(&json!({
            "seq": 3,
            "type": "request",
            "command": "launch",
            "arguments": {"file": "1plain.kt", "cwd": root.to_string_lossy()}
        }));
        let rel_rewritten = rewrite_dap_client_message(rel_launch.as_bytes(), &map).unwrap();
        assert_eq!(rel_rewritten["arguments"]["mainClass"], "_1plainKt");

        // Explicit mainClass stays untouched (returns None)
        let explicit_launch = encode_lsp(&json!({
            "seq": 4,
            "type": "request",
            "command": "launch",
            "arguments": {"file": kt_file.to_string_lossy(), "mainClass": "com.other.Explicit"}
        }));
        assert!(rewrite_dap_client_message(explicit_launch.as_bytes(), &map).is_none());

        // Bracketed @file:[...] and raw string before/after
        assert_eq!(
            derive_kotlin_main_class(
                "/w/Main.kt",
                "@file:[Suppress(\"unused\") JvmName(\"Bracketed\")]\npackage p\nfun main() {}"
            )
            .as_deref(),
            Some("p.Bracketed")
        );
        assert_eq!(
            derive_kotlin_main_class(
                "/w/Main.kt",
                "val s = \"\"\"\npackage fake.pkg\n@file:JvmName(\"Fake\")\n\"\"\"\nfun main() {}"
            )
            .as_deref(),
            Some("MainKt")
        );

        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_jrt_and_zip_stack_traces_and_jrt_breakpoints_and_preserves_half_close_reply() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-jrt-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        // Register a cached decompiled jrt:// URI and verify setBreakpoints reverse-maps it
        let jrt_uri = "jrt:///Library/Java/Home!/java.base/java/lang/String.class";
        let cached_jrt = map
            .register_decompiled(jrt_uri, "package java.lang; class String {}", Some("java"))
            .unwrap();
        let cached_jrt_path = file_uri_to_path(&cached_jrt)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let bp_jrt = encode_lsp(&json!({
            "seq": 5,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {"source": {"path": cached_jrt_path}, "breakpoints": [{"line": 1}]}
        }));
        let bp_rewritten = rewrite_dap_client_message(bp_jrt.as_bytes(), &map).unwrap();
        assert_eq!(bp_rewritten["arguments"]["source"]["path"], jrt_uri);

        // Create a .zip source archive and verify stackTrace resolves .zip!/
        let zip_path = root.join("src.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(file);
            w.start_file("java.base/java/lang/Object.java", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"package java.lang; public class Object {}")
                .unwrap();
            w.finish().unwrap();
        }
        let zip_uri = format!(
            "jar://{}!/java.base/java/lang/Object.java",
            zip_path.to_string_lossy()
        );
        let st_zip = encode_lsp(&json!({
            "seq": 6,
            "request_seq": 6,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [
                    {"id": 1, "name": "Object.<init>", "source": {"path": zip_uri, "sourceReference": 11}},
                    {"id": 2, "name": "String.<init>", "source": {"path": jrt_uri, "sourceReference": 12}}
                ]
            }
        }));
        let st_rewritten = rewrite_dap_server_message(st_zip.as_bytes(), &map).unwrap();
        let frame0_path = st_rewritten["body"]["stackFrames"][0]["source"]["path"]
            .as_str()
            .unwrap();
        assert!(Path::new(frame0_path).is_file());
        assert!(st_rewritten["body"]["stackFrames"][0]["source"]
            .get("sourceReference")
            .is_none());
        // Already-cached jrt:// also resolves synchronously via uri_map
        let frame1_path = st_rewritten["body"]["stackFrames"][1]["source"]["path"]
            .as_str()
            .unwrap();
        assert!(Path::new(frame1_path).is_file());

        // Half-close: client sends disconnect + shuts down write side, still receives server reply
        let mock_server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let server_port = mock_server.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (mut sock, _) = mock_server.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = LspReader::new(BufReader::new(sock.try_clone().unwrap()));
            let raw = reader.read_message().unwrap().unwrap();
            let req = parse_lsp_content(&raw).unwrap();
            assert_eq!(req["command"], "disconnect");
            // Wait for client's clean EOF before replying
            assert!(reader.read_message().unwrap().is_none());
            let resp = encode_lsp(&json!({
                "seq": 9,
                "request_seq": 7,
                "type": "response",
                "success": true,
                "command": "disconnect"
            }));
            write_raw(&mut sock, resp.as_bytes()).unwrap();
        });

        let shutdown = Arc::new(AtomicBool::new(false));
        let relay_port =
            spawn_one_shot_relay(server_port, map, None, shutdown, Duration::from_secs(5)).unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let disc = encode_lsp(&json!({
            "seq": 7,
            "type": "request",
            "command": "disconnect"
        }));
        write_raw(&mut client, disc.as_bytes()).unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let mut client_reader = LspReader::new(BufReader::new(client));
        let reply = parse_lsp_content(&client_reader.read_message().unwrap().unwrap()).unwrap();
        assert_eq!(reply["command"], "disconnect");
        assert_eq!(reply["success"], true);

        srv.join().unwrap();
        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_file_uris_in_stack_trace_breakpoints_scopes_and_events_but_not_variables() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-fileuri-{}", std::process::id()));
        cleanup_dir(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        // stackTrace with file:// URI (with percent-encoded space) and file://localhost/
        let st_raw = encode_lsp(&json!({
            "seq": 10,
            "request_seq": 2,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [
                    {
                        "id": 7,
                        "name": "main",
                        "line": 12,
                        "source": {"name": "Main.kt", "path": "file:///Users/dev/my%20proj/Main.kt"}
                    },
                    {
                        "id": 8,
                        "name": "helper",
                        "line": 20,
                        "source": {"name": "Helper.kt", "path": "file://localhost/Users/dev/Helper.kt"}
                    }
                ]
            }
        }));
        let st = rewrite_dap_server_message(st_raw.as_bytes(), &map).unwrap();
        assert_eq!(
            st["body"]["stackFrames"][0]["source"]["path"],
            "/Users/dev/my proj/Main.kt"
        );
        assert_eq!(
            st["body"]["stackFrames"][1]["source"]["path"],
            "/Users/dev/Helper.kt"
        );

        // breakpoint event
        let bp_evt_raw = encode_lsp(&json!({
            "seq": 11,
            "type": "event",
            "event": "breakpoint",
            "body": {
                "reason": "changed",
                "breakpoint": {
                    "id": 1,
                    "verified": true,
                    "source": {"name": "Main.kt", "path": "file:///Users/dev/Main.kt"}
                }
            }
        }));
        let bp_evt = rewrite_dap_server_message(bp_evt_raw.as_bytes(), &map).unwrap();
        assert_eq!(
            bp_evt["body"]["breakpoint"]["source"]["path"],
            "/Users/dev/Main.kt"
        );

        // scopes response
        let scopes_raw = encode_lsp(&json!({
            "seq": 12,
            "request_seq": 3,
            "type": "response",
            "success": true,
            "command": "scopes",
            "body": {
                "scopes": [
                    {"name": "Locals", "variablesReference": 1, "source": {"path": "file:///Users/dev/Main.kt"}}
                ]
            }
        }));
        let scopes = rewrite_dap_server_message(scopes_raw.as_bytes(), &map).unwrap();
        assert_eq!(scopes["body"]["scopes"][0]["source"]["path"], "/Users/dev/Main.kt");

        // variables response whose value happens to contain "file://..." must NOT be rewritten
        let vars_raw = encode_lsp(&json!({
            "seq": 13,
            "request_seq": 4,
            "type": "response",
            "success": true,
            "command": "variables",
            "body": {
                "variables": [
                    {"name": "url", "value": "\"file:///Users/dev/Main.kt\"", "variablesReference": 0}
                ]
            }
        }));
        assert!(rewrite_dap_server_message(vars_raw.as_bytes(), &map).is_none());

        // stackTrace with IntelliJ async/coroutine caption frame (id = -1) and negative line
        // must be sanitized to valid u64 values even when there are no archive/file URIs.
        let caption_st = encode_lsp(&json!({
            "seq": 14,
            "request_seq": 5,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [
                    {
                        "id": 1,
                        "name": "myTest",
                        "line": 10,
                        "column": 1
                    },
                    {
                        "id": -1,
                        "name": "Async stack trace",
                        "line": 0,
                        "column": 0,
                        "presentationHint": "label"
                    },
                    {
                        "id": -2,
                        "name": "Synthetic",
                        "line": -1,
                        "column": -1,
                        "presentationHint": "label"
                    }
                ]
            }
        }));
        let sanitized = rewrite_dap_server_message(caption_st.as_bytes(), &map).unwrap();
        let frames = sanitized["body"]["stackFrames"].as_array().unwrap();
        assert_eq!(frames[0]["id"], 1);
        assert_eq!(frames[1]["id"], 1_000_000_001u64);
        assert_eq!(frames[2]["id"], 1_000_000_002u64);
        assert_eq!(frames[2]["line"], 0);
        assert_eq!(frames[2]["column"], 0);

        cleanup_dir(&root);
    }

    #[test]
    fn stack_trace_decompiles_uncached_bytecode_with_dedup_budget_and_timeout_cancel() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-decompile-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        // Wire a pipe-backed SharedStdin so a responder thread can read LSP decompile requests
        // and fulfill them via PendingResponses.
        let (stdin_read, stdin_write) = std::io::pipe().unwrap();
        let shared_stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(stdin_write))));
        let pending = Arc::new(PendingResponses::new());
        let pending_bg = Arc::clone(&pending);
        let decompile_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let decompile_calls_bg = Arc::clone(&decompile_calls);

        let responder = thread::spawn(move || {
            let mut reader = LspReader::new(BufReader::new(stdin_read));
            let mut cancelled_ids = Vec::new();
            while let Ok(Some(raw)) = reader.read_message() {
                let msg = parse_lsp_content(&raw).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
                    if let Some(id) = msg["params"]["id"].as_str() {
                        cancelled_ids.push(id.to_string());
                    }
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) == Some("workspace/executeCommand") {
                    decompile_calls_bg.fetch_add(1, Ordering::SeqCst);
                    let id = msg["id"].as_str().unwrap().to_string();
                    let uri = msg["params"]["arguments"][0].as_str().unwrap().to_string();
                    if uri.contains("Slow.class") {
                        // Do not reply so timeout + $/cancelRequest path runs
                        continue;
                    }
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "code": format!("// decompiled {}\nclass Stub {{}}", uri),
                            "language": "kotlin"
                        }
                    });
                    pending_bg.complete(&id, resp);
                }
            }
            cancelled_ids
        });

        let decompiler = DapDecompiler::with_timeout(
            Arc::clone(&shared_stdin),
            Arc::clone(&pending),
            Duration::from_millis(120),
        );

        // 10 unique frames + 1 duplicate of frame 0:
        // Only MAX_DAP_DECOMPILES_PER_STACK (8) unique URIs should be decompiled; duplicate reuses cache.
        let mut frames = Vec::new();
        for i in 0..10 {
            let uri = if i == 0 {
                "jrt:///Library/Java/Home!/java.base/java/lang/Foo0.class".to_string()
            } else {
                format!("jar:///lib/dep.jar!/com/example/Class{}.class", i)
            };
            frames.push(json!({
                "id": i + 1,
                "name": format!("f{}", i),
                "source": {"name": format!("Class{}.class", i), "path": uri, "sourceReference": 99}
            }));
        }
        // Duplicate of frame 0 at the end should resolve from cache without consuming budget
        frames.push(json!({
            "id": 99,
            "name": "f0_dup",
            "source": {
                "name": "Foo0.class",
                "path": "jrt:///Library/Java/Home!/java.base/java/lang/Foo0.class",
                "sourceReference": 99
            }
        }));

        let st_raw = encode_lsp(&json!({
            "seq": 20,
            "request_seq": 5,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {"stackFrames": frames}
        }));
        let (rewritten_opt, _) =
            rewrite_dap_server_message_full(st_raw.as_bytes(), &map, Some(&decompiler), None);
        let rewritten = rewritten_opt.unwrap();
        let out_frames = rewritten["body"]["stackFrames"].as_array().unwrap();

        assert_eq!(decompile_calls.load(Ordering::SeqCst), MAX_DAP_DECOMPILES_PER_STACK);
        for i in 0..MAX_DAP_DECOMPILES_PER_STACK {
            let src = &out_frames[i]["source"];
            let p = src["path"].as_str().unwrap();
            assert!(Path::new(p).is_file(), "frame {} should be decompiled", i);
            assert!(src.get("sourceReference").is_none());
        }
        // Frames 8 and 9 exceeded the per-stack budget and remain untouched
        for i in MAX_DAP_DECOMPILES_PER_STACK..10 {
            let src = &out_frames[i]["source"];
            assert!(src["path"].as_str().unwrap().starts_with("jar://"));
            assert_eq!(src["sourceReference"], 99);
        }
        // Duplicate frame 10 resolved from cache with no extra decompile call
        assert_eq!(
            out_frames[10]["source"]["path"],
            out_frames[0]["source"]["path"]
        );
        assert!(out_frames[10]["source"].get("sourceReference").is_none());

        // Timeout test: Slow.class times out, leaves frame untouched, and emits $/cancelRequest
        let slow_uri = "jar:///lib/dep.jar!/com/example/Slow.class";
        let slow_raw = encode_lsp(&json!({
            "seq": 21,
            "request_seq": 6,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [{
                    "id": 1,
                    "name": "slow",
                    "source": {"name": "Slow.class", "path": slow_uri, "sourceReference": 7}
                }]
            }
        }));
        let (slow_rewritten, _) =
            rewrite_dap_server_message_full(slow_raw.as_bytes(), &map, Some(&decompiler), None);
        assert!(slow_rewritten.is_none());

        // Close pipe so responder thread exits and returns cancelled IDs
        drop(decompiler);
        drop(shared_stdin);
        let cancelled = responder.join().unwrap();
        assert_eq!(cancelled.len(), 1);

        cleanup_dir(&root);
    }

    #[test]
    fn smart_launch_detects_object_companion_main_and_monorepo_cwd() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-smart-{}", std::process::id()));
        cleanup_dir(&root);
        let sub = root.join("svc-a");
        let src_dir = sub.join("src/main/kotlin/com/example");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(sub.join("settings.gradle.kts"), "rootProject.name = \"svc-a\"\n").unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        // object App { @JvmStatic fun main } inside monorepo subproject
        let obj_file = src_dir.join("App.kt");
        std::fs::write(
            &obj_file,
            "package com.example\nobject App {\n    @JvmStatic\n    fun main(args: Array<String>) {}\n}\n",
        )
        .unwrap();
        let launch_obj = encode_lsp(&json!({
            "seq": 1,
            "type": "request",
            "command": "launch",
            "arguments": {
                "file": obj_file.to_string_lossy(),
                "cwd": root.to_string_lossy()
            }
        }));
        let out_obj = rewrite_dap_client_message(launch_obj.as_bytes(), &map).unwrap();
        assert_eq!(out_obj["arguments"]["mainClass"], "com.example.App");
        assert_eq!(
            out_obj["arguments"]["cwd"],
            sub.to_string_lossy().as_ref()
        );

        // class Runner { companion object { @JvmStatic fun main } }
        let comp_file = src_dir.join("Runner.kt");
        std::fs::write(
            &comp_file,
            "package com.example\nclass Runner {\n    companion object {\n        @kotlin.jvm.JvmStatic\n        fun main(args: Array<String>) {}\n    }\n}\n",
        )
        .unwrap();
        assert_eq!(
            derive_kotlin_main_class(
                comp_file.to_str().unwrap(),
                &std::fs::read_to_string(&comp_file).unwrap()
            )
            .as_deref(),
            Some("com.example.Runner")
        );

        // Single-project cwd (already has settings.gradle.kts) is NOT rewritten
        let single_launch = encode_lsp(&json!({
            "seq": 2,
            "type": "request",
            "command": "launch",
            "arguments": {
                "file": obj_file.to_string_lossy(),
                "cwd": sub.to_string_lossy(),
                "mainClass": "com.example.App"
            }
        }));
        assert!(rewrite_dap_client_message(single_launch.as_bytes(), &map).is_none());

        cleanup_dir(&root);
    }

    #[cfg(unix)]
    #[test]
    fn relays_test_mode_launch_to_attach_and_handles_early_failure() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("kotlin-dap-testmode-{}", std::process::id()));
        cleanup_dir(&root);
        let src_dir = root.join("src/test/kotlin/com/example");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "rootProject.name = \"demo\"\n").unwrap();
        let test_file = src_dir.join("DemoTest.kt");
        std::fs::write(
            &test_file,
            "package com.example\nclass DemoTest {\n    @Test fun works() {}\n}\n",
        )
        .unwrap();

        let gradlew = root.join("gradlew");
        std::fs::write(
            &gradlew,
            "#!/bin/sh\necho 'Building tests...'\necho 'Listening for transport dt_socket at address: 5005'\nsleep 30\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&gradlew).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gradlew, perms).unwrap();

        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let mock_server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let server_port = mock_server.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (mut sock, _) = mock_server.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = LspReader::new(BufReader::new(sock.try_clone().unwrap()));
            let raw = reader.read_message().unwrap().unwrap();
            let req = parse_lsp_content(&raw).unwrap();
            assert_eq!(req["command"], "attach");
            assert_eq!(req["seq"], 42);
            assert_eq!(req["arguments"]["hostName"], "127.0.0.1");
            assert!(req["arguments"]["port"].as_u64().unwrap() > 0);

            let resp = encode_lsp(&json!({
                "seq": 100,
                "request_seq": 42,
                "type": "response",
                "success": true,
                "command": "attach"
            }));
            write_raw(&mut sock, resp.as_bytes()).unwrap();
        });

        let shutdown = Arc::new(AtomicBool::new(false));
        let relay_port = spawn_one_shot_relay(
            server_port,
            map.clone(),
            None,
            Arc::clone(&shutdown),
            Duration::from_secs(5),
        )
        .unwrap();

        let mut client = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let launch_req = encode_lsp(&json!({
            "seq": 42,
            "type": "request",
            "command": "launch",
            "arguments": {
                "testMode": true,
                "file": test_file.to_string_lossy(),
                "cwd": root.to_string_lossy(),
                "testClass": "DemoTest",
                "testMethod": "works"
            }
        }));
        write_raw(&mut client, launch_req.as_bytes()).unwrap();

        let mut reader = LspReader::new(BufReader::new(client.try_clone().unwrap()));
        let mut saw_output = false;
        let launch_reply = loop {
            let raw = reader.read_message().unwrap().unwrap();
            let msg = parse_lsp_content(&raw).unwrap();
            if msg["type"] == "event" && msg["event"] == "output" {
                saw_output = true;
                continue;
            }
            break msg;
        };
        assert!(saw_output, "expected live DAP output events from test runner");
        assert_eq!(launch_reply["type"], "response");
        assert_eq!(launch_reply["request_seq"], 42);
        assert_eq!(launch_reply["command"], "launch");
        assert_eq!(launch_reply["success"], true);

        drop(reader);
        drop(client);
        srv.join().unwrap();

        // Failure path: ./gradlew exits immediately with compile error -> relay replies directly
        std::fs::write(&gradlew, "#!/bin/sh\necho 'Compilation failed' >&2\nexit 1\n").unwrap();
        let mock_server2 = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let server_port2 = mock_server2.local_addr().unwrap().port();
        let srv2 = thread::spawn(move || {
            let (sock, _) = mock_server2.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = LspReader::new(BufReader::new(sock));
            // Server must NOT receive any attach request on early failure
            assert!(reader.read_message().unwrap().is_none());
        });

        let relay_port2 = spawn_one_shot_relay(
            server_port2,
            map,
            None,
            shutdown,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut client2 = TcpStream::connect(("127.0.0.1", relay_port2)).unwrap();
        client2
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write_raw(&mut client2, launch_req.as_bytes()).unwrap();

        let mut reader2 = LspReader::new(BufReader::new(client2.try_clone().unwrap()));
        let err_reply = loop {
            let raw = reader2.read_message().unwrap().unwrap();
            let msg = parse_lsp_content(&raw).unwrap();
            if msg["type"] == "event" && msg["event"] == "output" {
                continue;
            }
            break msg;
        };
        assert_eq!(err_reply["type"], "response");
        assert_eq!(err_reply["request_seq"], 42);
        assert_eq!(err_reply["command"], "launch");
        assert_eq!(err_reply["success"], false);
        let err_msg = err_reply["message"].as_str().unwrap();
        assert!(err_msg.contains("before JDWP debugger became ready"), "got: {err_msg}");
        assert!(err_msg.contains("Compilation failed"), "got: {err_msg}");

        drop(reader2);
        drop(client2);
        srv2.join().unwrap();
        cleanup_dir(&root);
    }
}

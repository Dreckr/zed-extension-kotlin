//! kotlin-lsp-proxy — a native stdio proxy in front of JetBrains `kotlin-lsp`.
//!
//! Resolves archive-internal (`jar://`, `jar!/`, `zip!/`, `jrt://`) URIs bidirectionally:
//! - Fast path (LSP → Zed): extracts readable `.kt`/`.java` source entries from `-sources.jar` /
//!   `src.zip` locally into `<temp>/kotlin-lsp-sources/` with `.uri` sidecars.
//! - Async fallback (LSP → Zed): invokes `kotlin-lsp`'s `workspace/executeCommand` `"decompile"`
//!   for compiled `.class` / `.kotlin_builtins` / `.kotlin_metadata` / `.knm` / `jrt://` targets
//!   and caches decompiled code with `.kt`/`.java` extensions from `result.language`.
//! - Reverse path (Zed → LSP): rewrites requests targeting cached library files back to their
//!   original virtual URI so nested Go-to-Definition and Hover work.
//!
//! Usage: `kotlin-lsp-proxy <kotlin-lsp-binary> [args...]`

#[macro_use]
mod log;
mod commands;
mod decompile;
mod lsp;
mod output;
mod pending;
mod platform;
mod resolve;
mod uri_map;

use decompile::{ActiveRewrites, DecompileCoordinator, Priority, RewriteJob, SharedStdin};
use lsp::{contains_subslice, encode_lsp, parse_lsp_content, raw_has_id, write_raw, LspReader};
use output::Output;
use pending::PendingResponses;
use platform::spawn_parent_monitor;
use resolve::{
    collect_decompile_uris, response_rewrite_kind, rewrite_request_uris, rewrite_response,
    route_notification, CachedDocMode, NotificationAction, ResponseRewriteKind,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    env,
    io::{self, BufReader},
    process::{self, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use uri_map::UriMap;

const DEFAULT_CACHED_DOC_MODE: CachedDocMode = CachedDocMode::RewriteToArchive;
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(5);

struct ProxyState {
    tracked: Mutex<HashMap<Value, ResponseRewriteKind>>,
    initialize_id: Mutex<Option<Value>>,
    decompile_supported: AtomicBool,
    job_counter: AtomicU64,
    pending: Arc<PendingResponses>,
    uri_map: UriMap,
}

impl ProxyState {
    fn new(pending: Arc<PendingResponses>, uri_map: UriMap) -> Self {
        Self {
            tracked: Mutex::new(HashMap::new()),
            initialize_id: Mutex::new(None),
            decompile_supported: AtomicBool::new(true),
            job_counter: AtomicU64::new(1),
            pending,
            uri_map,
        }
    }
}

#[derive(Debug, PartialEq)]
enum ClientAction {
    Raw,
    Rewritten(Value),
    Drop,
}

enum ServerAction {
    Raw,
    Rewritten(Value),
    Decompile(RewriteJob),
    Consumed,
}

fn handle_client_message(
    raw: &[u8],
    state: &ProxyState,
    cancel_active: impl FnOnce(&Value) -> bool,
    mode: CachedDocMode,
) -> ClientAction {
    let maybe_request = raw_has_id(raw);
    let maybe_cached = contains_subslice(raw, state.uri_map.cache_marker().as_bytes());
    let maybe_cancel = contains_subslice(raw, b"$/cancelRequest");
    if !maybe_request && !maybe_cached && !maybe_cancel {
        return ClientAction::Raw;
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return ClientAction::Raw;
    };

    if let Some(id) = msg.get("id").cloned() {
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            if method == "initialize" {
                *state.initialize_id.lock().unwrap() = Some(id);
            } else if let Some(kind) = response_rewrite_kind(method) {
                state.tracked.lock().unwrap().insert(id, kind);
            }
            if maybe_cached && rewrite_request_uris(&mut msg, &state.uri_map) {
                return ClientAction::Rewritten(msg);
            }
        }
        return ClientAction::Raw;
    }

    if msg.get("method").and_then(Value::as_str) == Some("$/cancelRequest") {
        if let Some(cancel_id) = msg.pointer("/params/id") {
            if cancel_active(cancel_id) {
                return ClientAction::Drop;
            }
            state.tracked.lock().unwrap().remove(cancel_id);
        }
        return ClientAction::Raw;
    }

    if maybe_cached {
        match route_notification(&msg, &state.uri_map, mode) {
            NotificationAction::ForwardRaw => ClientAction::Raw,
            NotificationAction::ForwardRewritten(rewritten) => ClientAction::Rewritten(rewritten),
            NotificationAction::Drop => ClientAction::Drop,
        }
    } else {
        ClientAction::Raw
    }
}

fn handle_server_message(raw: &[u8], state: &ProxyState) -> ServerAction {
    if !raw_has_id(raw) {
        return ServerAction::Raw;
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return ServerAction::Raw;
    };

    // Server-to-client requests carry both `"id"` and `"method"` in an independent
    // ID namespace; never evict a client request with the same ID.
    if msg.get("method").is_some() {
        return ServerAction::Raw;
    }

    let Some(id) = msg.get("id").cloned() else {
        return ServerAction::Raw;
    };

    if PendingResponses::is_proxy_id(&id) {
        if let Some(id_str) = id.as_str() {
            state.pending.complete(id_str, msg);
        }
        return ServerAction::Consumed;
    }

    {
        let mut init_id = state.initialize_id.lock().unwrap();
        if init_id.as_ref() == Some(&id) {
            *init_id = None;
            let supported = msg
                .pointer("/result/capabilities/executeCommandProvider/commands")
                .and_then(Value::as_array)
                .is_some_and(|cmds| cmds.iter().any(|c| c.as_str() == Some("decompile")));
            state.decompile_supported.store(supported, Ordering::Relaxed);
            return ServerAction::Raw;
        }
    }

    let Some(kind) = state.tracked.lock().unwrap().remove(&id) else {
        return ServerAction::Raw;
    };

    if state.decompile_supported.load(Ordering::Relaxed)
        && !collect_decompile_uris(&msg, kind, &state.uri_map).is_empty()
    {
        let token = state.job_counter.fetch_add(1, Ordering::Relaxed);
        let priority = match kind {
            ResponseRewriteKind::WorkspaceSymbols => Priority::Low,
            _ => Priority::High,
        };
        return ServerAction::Decompile(RewriteJob {
            request_id: id,
            token,
            kind,
            msg,
            priority,
        });
    }

    if rewrite_response(&mut msg, kind, &state.uri_map) {
        ServerAction::Rewritten(msg)
    } else {
        ServerAction::Raw
    }
}

fn cached_doc_mode() -> CachedDocMode {
    match env::var("KOTLIN_LSP_PROXY_CACHED_DOC_MODE").ok().as_deref() {
        Some("suppress") => CachedDocMode::Suppress,
        Some("rewrite") => CachedDocMode::RewriteToArchive,
        _ => DEFAULT_CACHED_DOC_MODE,
    }
}

fn write_shared_stdin(stdin_writer: &SharedStdin, bytes: &[u8]) -> io::Result<()> {
    let mut guard = stdin_writer.lock().unwrap();
    match guard.as_mut() {
        Some(w) => write_raw(&mut **w, bytes),
        None => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "child stdin closed",
        )),
    }
}

fn spawn_child(bin: &str, child_args: &[String]) -> io::Result<process::Child> {
    let mut cmd = Command::new(bin);
    cmd.args(child_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    #[cfg(windows)]
    if bin.ends_with(".bat") || bin.ends_with(".cmd") {
        cmd = Command::new("cmd");
        cmd.arg("/C")
            .arg(bin)
            .args(child_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
    }

    cmd.spawn()
}

fn main() {
    let output = Output::start();
    log::init(output.clone());

    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("Usage: kotlin-lsp-proxy <bin> [args...]");
        output.shutdown();
        process::exit(1);
    }

    let bin = &args[0];
    let child_args = &args[1..];

    lsp_info!("kotlin-lsp-proxy starting: bin={bin}");

    let mut child = spawn_child(bin, child_args).unwrap_or_else(|e| {
        eprintln!("Failed to spawn {bin}: {e}");
        lsp_error!("Failed to spawn {bin}: {e}");
        output.shutdown();
        process::exit(1);
    });

    lsp_info!("kotlin-lsp process spawned (pid={})", child.id());

    let shared_stdin: SharedStdin =
        Arc::new(Mutex::new(Some(Box::new(child.stdin.take().unwrap()))));
    let child_stdout = child.stdout.take().unwrap();
    let alive = Arc::new(AtomicBool::new(true));
    let client_eof = Arc::new(AtomicBool::new(false));

    let pending = Arc::new(PendingResponses::new());
    let uri_map = UriMap::default_temp();
    let active: ActiveRewrites = Arc::new(Mutex::new(HashMap::new()));
    let state = Arc::new(ProxyState::new(Arc::clone(&pending), uri_map.clone()));
    let decompile = DecompileCoordinator::new(
        Arc::clone(&shared_stdin),
        Arc::clone(&pending),
        uri_map,
        output.clone(),
        active,
    );
    let mode = cached_doc_mode();

    // --- Thread 1: Zed stdin -> kotlin-lsp stdin ---
    let stdin_writer = Arc::clone(&shared_stdin);
    let alive_in = Arc::clone(&alive);
    let client_eof_in = Arc::clone(&client_eof);
    let state_in = Arc::clone(&state);
    let decompile_in = decompile.clone();
    thread::spawn(move || {
        let stdin = io::stdin().lock();
        let mut reader = LspReader::new(BufReader::new(stdin));
        while alive_in.load(Ordering::Relaxed) {
            match reader.read_message() {
                Ok(Some(raw)) => {
                    let action = handle_client_message(
                        &raw,
                        &state_in,
                        |id| decompile_in.cancel_request(id),
                        mode,
                    );
                    let write_res = match action {
                        ClientAction::Raw => write_shared_stdin(&stdin_writer, &raw),
                        ClientAction::Rewritten(msg) => {
                            let encoded = encode_lsp(&msg);
                            write_shared_stdin(&stdin_writer, encoded.as_bytes())
                        }
                        ClientAction::Drop => Ok(()),
                    };
                    if write_res.is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        // Close child stdin immediately so kotlin-lsp observes EOF and shuts down gracefully.
        let _ = stdin_writer.lock().unwrap().take();
        client_eof_in.store(true, Ordering::Relaxed);
    });

    // --- Thread 2: kotlin-lsp stdout -> Zed stdout ---
    let alive_out = Arc::clone(&alive);
    let state_out = Arc::clone(&state);
    let decompile_out = decompile.clone();
    let output_out = output.clone();
    let stdout_thread = thread::spawn(move || {
        let mut reader = LspReader::new(BufReader::new(child_stdout));
        while alive_out.load(Ordering::Relaxed) {
            match reader.read_message() {
                Ok(Some(raw)) => match handle_server_message(&raw, &state_out) {
                    ServerAction::Rewritten(msg) => output_out.send_value(&msg),
                    ServerAction::Raw => output_out.send_raw(raw),
                    ServerAction::Decompile(job) => decompile_out.submit(job),
                    ServerAction::Consumed => {}
                },
                Ok(None) | Err(_) => break,
            }
        }
    });

    // --- Thread 3: terminate kotlin-lsp if Zed dies ---
    spawn_parent_monitor(Arc::clone(&alive), child.id());

    // Two-phase shutdown:
    // - On hard abort (parent died or broken Zed stdout): kill immediately.
    // - On normal client stdin EOF: grant a 5s grace period so IntelliJ can flush caches cleanly.
    let mut eof_since: Option<Instant> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if !alive.load(Ordering::Relaxed) || output.failed() => {
                let _ = child.kill();
                break child.wait();
            }
            Ok(None) if client_eof.load(Ordering::Relaxed) => {
                let started = *eof_since.get_or_insert_with(Instant::now);
                if started.elapsed() >= SHUTDOWN_GRACE_PERIOD {
                    let _ = child.kill();
                    break child.wait();
                }
                thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(error) => break Err(error),
        }
    };

    alive.store(false, Ordering::Relaxed);
    let _ = shared_stdin.lock().unwrap().take();
    pending.clear();
    decompile.shutdown();
    let _ = stdout_thread.join();
    lsp_info!("kotlin-lsp process exited: {status:?}");
    output.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use zip::write::SimpleFileOptions;

    fn fixture_jar(dir: &Path) -> PathBuf {
        let zip_path = dir.join("stdlib-sources.jar");
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut w = zip::ZipWriter::new(file);
        w.start_file("kotlin/Boolean.kt", SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"public expect class Boolean : Comparable<Boolean>")
            .unwrap();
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
    fn did_open_with_id_in_payload_is_treated_as_notification_not_request() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-main-id-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let jar_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let cached = map
            .extract_and_register(&jar_uri, &jar.to_string_lossy(), "kotlin/Boolean.kt")
            .unwrap();
        let state = ProxyState::new(Arc::new(PendingResponses::new()), map);

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "id": 999,
                "textDocument": {
                    "uri": cached,
                    "languageId": "kotlin",
                    "version": 1,
                    "text": "public expect class Boolean"
                }
            }
        });
        let raw = encode_lsp(&notif);
        assert!(lsp::raw_has_id(raw.as_bytes()));

        assert_eq!(
            handle_client_message(raw.as_bytes(), &state, |_| false, CachedDocMode::Suppress),
            ClientAction::Drop
        );
        match handle_client_message(
            raw.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        ) {
            ClientAction::Rewritten(msg) => {
                assert_eq!(msg["params"]["textDocument"]["uri"], jar_uri);
            }
            other => panic!("expected Rewritten, got {other:?}"),
        }
        assert!(state.tracked.lock().unwrap().is_empty());

        cleanup_dir(&root);
    }

    #[test]
    fn round_trip_definition_then_nested_hover_and_definition() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-main-rt-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let jar_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let state = ProxyState::new(Arc::new(PendingResponses::new()), map);

        let def_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "textDocument/definition",
            "params": {
                "textDocument": {"uri": "file:///workspace/Main.kt"},
                "position": {"line": 1, "character": 5}
            }
        }));
        assert_eq!(
            handle_client_message(
                def_req.as_bytes(),
                &state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        );

        let def_resp = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "result": [{"uri": jar_uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 7}}}]
        }));
        let cached_uri = match handle_server_message(def_resp.as_bytes(), &state) {
            ServerAction::Rewritten(msg) => msg["result"][0]["uri"].as_str().unwrap().to_string(),
            _ => panic!("expected Rewritten"),
        };
        assert!(cached_uri.starts_with("file://"));

        let hover_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "textDocument/hover",
            "params": {
                "textDocument": {"uri": cached_uri},
                "position": {"line": 0, "character": 20}
            }
        }));
        match handle_client_message(
            hover_req.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        ) {
            ClientAction::Rewritten(msg) => {
                assert_eq!(msg["params"]["textDocument"]["uri"], jar_uri);
            }
            other => panic!("expected Rewritten hover, got {other:?}"),
        }

        let nested_def_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "textDocument/definition",
            "params": {
                "textDocument": {"uri": cached_uri},
                "position": {"line": 0, "character": 31}
            }
        }));
        match handle_client_message(
            nested_def_req.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        ) {
            ClientAction::Rewritten(msg) => {
                assert_eq!(msg["params"]["textDocument"]["uri"], jar_uri);
            }
            other => panic!("expected Rewritten nested definition, got {other:?}"),
        }
        assert_eq!(
            state.tracked.lock().unwrap().get(&json!(12)),
            Some(&ResponseRewriteKind::Locations)
        );

        cleanup_dir(&root);
    }

    #[test]
    fn server_request_with_colliding_id_does_not_evict_inflight_client_request() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-main-col-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let jar_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let state = ProxyState::new(Arc::new(PendingResponses::new()), map);

        let def_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/definition",
            "params": {"textDocument": {"uri": "file:///workspace/Main.kt"}, "position": {"line": 0, "character": 0}}
        }));
        assert_eq!(
            handle_client_message(
                def_req.as_bytes(),
                &state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        );

        let srv_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "window/workDoneProgress/create",
            "params": {"token": "idx-1"}
        }));
        assert!(matches!(
            handle_server_message(srv_req.as_bytes(), &state),
            ServerAction::Raw
        ));

        let def_resp = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": [{"uri": jar_uri}]
        }));
        match handle_server_message(def_resp.as_bytes(), &state) {
            ServerAction::Rewritten(msg) => {
                assert!(msg["result"][0]["uri"]
                    .as_str()
                    .unwrap()
                    .starts_with("file://"));
            }
            _ => panic!("expected Rewritten after colliding server request"),
        }

        cleanup_dir(&root);
    }

    #[test]
    fn initialize_capability_check_enables_or_disables_decompile() {
        let state = ProxyState::new(
            Arc::new(PendingResponses::new()),
            UriMap::new(std::env::temp_dir().join("kotlin-lsp-init-cap")),
        );
        let init_req =
            encode_lsp(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
        assert_eq!(
            handle_client_message(
                init_req.as_bytes(),
                &state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        );
        let without_dec = encode_lsp(&json!({
            "jsonrpc":"2.0","id":1,
            "result":{"capabilities":{"executeCommandProvider":{"commands":["exportWorkspace"]}}}
        }));
        assert!(matches!(
            handle_server_message(without_dec.as_bytes(), &state),
            ServerAction::Raw
        ));
        assert!(!state.decompile_supported.load(Ordering::Relaxed));

        let init_req2 =
            encode_lsp(&json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}));
        handle_client_message(
            init_req2.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );
        let with_dec = encode_lsp(&json!({
            "jsonrpc":"2.0","id":2,
            "result":{"capabilities":{"executeCommandProvider":{"commands":["decompile","exportWorkspace"]}}}
        }));
        assert!(matches!(
            handle_server_message(with_dec.as_bytes(), &state),
            ServerAction::Raw
        ));
        assert!(state.decompile_supported.load(Ordering::Relaxed));
    }

    #[test]
    fn proxy_owned_response_routes_to_pending_not_zed() {
        let pending = Arc::new(PendingResponses::new());
        let (proxy_id, rx) = pending.register();
        let state = ProxyState::new(
            Arc::clone(&pending),
            UriMap::new(std::env::temp_dir().join("kotlin-lsp-pending-route")),
        );
        let resp = encode_lsp(&json!({
            "jsonrpc":"2.0","id":proxy_id,"result":{"code":"class X","language":"kotlin"}
        }));
        assert!(matches!(
            handle_server_message(resp.as_bytes(), &state),
            ServerAction::Consumed
        ));
        assert_eq!(rx.recv().unwrap()["result"]["code"], "class X");
    }

    #[test]
    fn server_response_with_uncached_binary_dispatches_async_when_supported_else_raw() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-disp-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let state = ProxyState::new(
            Arc::new(PendingResponses::new()),
            UriMap::new(root.join("kotlin-lsp-sources")),
        );

        let def_req = encode_lsp(&json!({"jsonrpc":"2.0","id":1,"method":"textDocument/definition","params":{"textDocument":{"uri":"file:///w/Main.kt"},"position":{"line":0,"character":0}}}));
        handle_client_message(
            def_req.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );

        let bin_resp = encode_lsp(&json!({"jsonrpc":"2.0","id":1,"result":[{"uri":"jar:///a.jar!/kotlin/kotlin.kotlin_builtins"}]}));
        match handle_server_message(bin_resp.as_bytes(), &state) {
            ServerAction::Decompile(job) => {
                assert_eq!(job.priority, Priority::High);
                assert_eq!(job.request_id, json!(1));
            }
            _ => panic!("expected ServerAction::Decompile"),
        }

        state.decompile_supported.store(false, Ordering::Relaxed);
        let def_req2 = encode_lsp(&json!({"jsonrpc":"2.0","id":2,"method":"textDocument/definition","params":{"textDocument":{"uri":"file:///w/Main.kt"},"position":{"line":0,"character":0}}}));
        handle_client_message(
            def_req2.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );
        let bin_resp2 = encode_lsp(&json!({"jsonrpc":"2.0","id":2,"result":[{"uri":"jar:///a.jar!/kotlin/kotlin.kotlin_builtins"}]}));
        assert!(matches!(
            handle_server_message(bin_resp2.as_bytes(), &state),
            ServerAction::Raw
        ));

        state.decompile_supported.store(true, Ordering::Relaxed);
        let def_req3 = encode_lsp(&json!({"jsonrpc":"2.0","id":3,"method":"textDocument/definition","params":{"textDocument":{"uri":"file:///w/Main.kt"},"position":{"line":0,"character":0}}}));
        handle_client_message(
            def_req3.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );
        let src_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let src_resp = encode_lsp(&json!({"jsonrpc":"2.0","id":3,"result":[{"uri":src_uri}]}));
        assert!(matches!(
            handle_server_message(src_resp.as_bytes(), &state),
            ServerAction::Rewritten(_)
        ));

        cleanup_dir(&root);
    }

    #[test]
    fn cancel_request_consumes_active_job_and_forwards_tracked_job() {
        let state = ProxyState::new(
            Arc::new(PendingResponses::new()),
            UriMap::new(std::env::temp_dir().join("kotlin-lsp-cancel-route")),
        );
        let def_req = encode_lsp(&json!({"jsonrpc":"2.0","id":7,"method":"textDocument/definition","params":{"textDocument":{"uri":"file:///w/Main.kt"},"position":{"line":0,"character":0}}}));
        handle_client_message(
            def_req.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );

        let cancel_7 =
            encode_lsp(&json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":7}}));
        assert_eq!(
            handle_client_message(
                cancel_7.as_bytes(),
                &state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        );
        assert!(state.tracked.lock().unwrap().is_empty());

        let cancel_8 =
            encode_lsp(&json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":8}}));
        assert_eq!(
            handle_client_message(
                cancel_8.as_bytes(),
                &state,
                |id| id == &json!(8),
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Drop
        );
    }

    #[test]
    fn inlay_hint_resolve_routes_sync_rewrite_and_high_priority_decompile() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-main-inlay-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let state = ProxyState::new(
            Arc::new(PendingResponses::new()),
            UriMap::new(root.join("kotlin-lsp-sources")),
        );

        let req_bin = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "inlayHint/resolve",
            "params": {"position": {"line": 1, "character": 2}, "label": [{"value": "Binary"}]}
        }));
        assert_eq!(
            handle_client_message(
                req_bin.as_bytes(),
                &state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        );
        let resp_bin = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 42,
            "result": {
                "position": {"line": 1, "character": 2},
                "label": [{"value": "Binary", "location": {"uri": "jrt:///opt/jdk!/java.base/java/lang/String.class"}}]
            }
        }));
        match handle_server_message(resp_bin.as_bytes(), &state) {
            ServerAction::Decompile(job) => {
                assert_eq!(job.priority, Priority::High);
                assert_eq!(job.kind, ResponseRewriteKind::InlayHintResolve);
                assert_eq!(job.request_id, json!(42));
            }
            _ => panic!("expected high-priority Decompile for inlayHint/resolve"),
        }

        let req_src = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 43,
            "method": "inlayHint/resolve",
            "params": {"position": {"line": 2, "character": 2}, "label": [{"value": "Boolean"}]}
        }));
        handle_client_message(
            req_src.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );
        let src_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let resp_src = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 43,
            "result": {
                "position": {"line": 2, "character": 2},
                "label": [{"value": "Boolean", "location": {"uri": src_uri}}]
            }
        }));
        match handle_server_message(resp_src.as_bytes(), &state) {
            ServerAction::Rewritten(msg) => {
                assert!(msg["result"]["label"][0]["location"]["uri"]
                    .as_str()
                    .unwrap()
                    .starts_with("file://"));
            }
            _ => panic!("expected sync Rewritten for inlayHint/resolve"),
        }

        cleanup_dir(&root);
    }
}

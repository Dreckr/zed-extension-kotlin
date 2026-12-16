//! kotlin-lsp-proxy — a native stdio proxy in front of JetBrains `kotlin-lsp`.
//!
//! Resolves archive-internal (`jar://`, `jar!/`, `zip!/`) URIs bidirectionally:
//! - Forward (LSP → Zed): extracts source entries into deterministic read-only
//!   cached files under `<temp>/kotlin-lsp-sources/` with `.uri` sidecars and
//!   rewrites location/symbol/hierarchy URIs to `file://`.
//! - Reverse (Zed → LSP): rewrites requests targeting cached library files back
//!   to their original archive URI so nested Go-to-Definition and Hover work.
//!
//! Usage: `kotlin-lsp-proxy <kotlin-lsp-binary> [args...]`

#[macro_use]
mod log;
mod decompile;
mod lsp;
mod output;
mod pending;
mod platform;
mod resolve;
mod uri_map;

use lsp::{
    contains_subslice, encode_lsp, parse_lsp_content, raw_has_id, write_raw, write_to_stdout,
    LspReader,
};
use platform::spawn_parent_monitor;
use resolve::{
    response_rewrite_kind, rewrite_request_uris, rewrite_response, route_notification,
    CachedDocMode, NotificationAction, ResponseRewriteKind,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    env,
    io::{self, BufReader},
    process::{self, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
};
use uri_map::UriMap;

const DEFAULT_CACHED_DOC_MODE: CachedDocMode = CachedDocMode::RewriteToArchive;

#[derive(Debug, PartialEq)]
enum ClientForward {
    Raw,
    Rewritten(Value),
    Drop,
}

#[derive(Debug, PartialEq)]
enum ServerForward {
    Raw,
    Rewritten(Value),
}

fn handle_client_message(
    raw: &[u8],
    tracked: &Mutex<HashMap<Value, ResponseRewriteKind>>,
    uri_map: &UriMap,
    mode: CachedDocMode,
) -> ClientForward {
    let maybe_request = raw_has_id(raw);
    let maybe_cached = contains_subslice(raw, uri_map.cache_marker().as_bytes());
    if !maybe_request && !maybe_cached {
        return ClientForward::Raw;
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return ClientForward::Raw;
    };

    if let Some(id) = msg.get("id").cloned() {
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            if let Some(kind) = response_rewrite_kind(method) {
                tracked.lock().unwrap().insert(id, kind);
            }
            if maybe_cached && rewrite_request_uris(&mut msg, uri_map) {
                return ClientForward::Rewritten(msg);
            }
        }
        return ClientForward::Raw;
    }

    if maybe_cached {
        match route_notification(&msg, uri_map, mode) {
            NotificationAction::ForwardRaw => ClientForward::Raw,
            NotificationAction::ForwardRewritten(rewritten) => ClientForward::Rewritten(rewritten),
            NotificationAction::Drop => ClientForward::Drop,
        }
    } else {
        ClientForward::Raw
    }
}

fn handle_server_message(
    raw: &[u8],
    tracked: &Mutex<HashMap<Value, ResponseRewriteKind>>,
    uri_map: &UriMap,
) -> ServerForward {
    if !raw_has_id(raw) {
        return ServerForward::Raw;
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return ServerForward::Raw;
    };

    // Server-to-client requests carry both `"id"` and `"method"` in an independent
    // ID namespace; never evict a client request with the same ID.
    if msg.get("method").is_some() {
        return ServerForward::Raw;
    }

    let kind = msg
        .get("id")
        .and_then(|id| tracked.lock().unwrap().remove(id));

    match kind {
        Some(kind) if rewrite_response(&mut msg, kind, uri_map) => ServerForward::Rewritten(msg),
        _ => ServerForward::Raw,
    }
}

fn cached_doc_mode() -> CachedDocMode {
    match env::var("KOTLIN_LSP_PROXY_CACHED_DOC_MODE").ok().as_deref() {
        Some("suppress") => CachedDocMode::Suppress,
        Some("rewrite") => CachedDocMode::RewriteToArchive,
        _ => DEFAULT_CACHED_DOC_MODE,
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
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("Usage: kotlin-lsp-proxy <bin> [args...]");
        process::exit(1);
    }

    let bin = &args[0];
    let child_args = &args[1..];

    lsp_info!("kotlin-lsp-proxy starting: bin={bin}");

    let mut child = spawn_child(bin, child_args).unwrap_or_else(|e| {
        eprintln!("Failed to spawn {bin}: {e}");
        lsp_error!("Failed to spawn {bin}: {e}");
        process::exit(1);
    });

    lsp_info!("kotlin-lsp process spawned (pid={})", child.id());

    let mut child_stdin = child.stdin.take().unwrap();
    let child_stdout = child.stdout.take().unwrap();
    let alive = Arc::new(AtomicBool::new(true));
    let tracked: Arc<Mutex<HashMap<Value, ResponseRewriteKind>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let uri_map = UriMap::default_temp();
    let mode = cached_doc_mode();

    // --- Thread 1: Zed stdin -> kotlin-lsp stdin ---
    // Move `child_stdin` directly into this thread so client EOF drops and closes
    // the child's stdin pipe instead of holding it open across `child.wait()`.
    let alive_in = Arc::clone(&alive);
    let tracked_in = Arc::clone(&tracked);
    let uri_map_in = uri_map.clone();
    thread::spawn(move || {
        let stdin = io::stdin().lock();
        let mut reader = LspReader::new(BufReader::new(stdin));
        while alive_in.load(Ordering::Relaxed) {
            match reader.read_message() {
                Ok(Some(raw)) => {
                    let forward = handle_client_message(&raw, &tracked_in, &uri_map_in, mode);
                    let write_res = match forward {
                        ClientForward::Raw => write_raw(&mut child_stdin, &raw),
                        ClientForward::Rewritten(msg) => {
                            let encoded = encode_lsp(&msg);
                            write_raw(&mut child_stdin, encoded.as_bytes())
                        }
                        ClientForward::Drop => Ok(()),
                    };
                    if write_res.is_err() {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        alive_in.store(false, Ordering::Relaxed);
    });

    // --- Thread 2: kotlin-lsp stdout -> Zed stdout ---
    let alive_out = Arc::clone(&alive);
    let tracked_out = Arc::clone(&tracked);
    let uri_map_out = uri_map.clone();
    let stdout_thread = thread::spawn(move || {
        let mut reader = LspReader::new(BufReader::new(child_stdout));
        while alive_out.load(Ordering::Relaxed) {
            match reader.read_message() {
                Ok(Some(raw)) => match handle_server_message(&raw, &tracked_out, &uri_map_out) {
                    ServerForward::Rewritten(msg) => write_to_stdout(&msg),
                    ServerForward::Raw => {
                        let _ = write_raw(&mut io::stdout().lock(), &raw);
                    }
                },
                Ok(None) | Err(_) => break,
            }
        }
        alive_out.store(false, Ordering::Relaxed);
    });

    // --- Thread 3: terminate kotlin-lsp if Zed dies ---
    spawn_parent_monitor(Arc::clone(&alive), child.id());

    let status = child.wait();
    alive.store(false, Ordering::Relaxed);
    let _ = stdout_thread.join();
    lsp_info!("kotlin-lsp process exited: {status:?}");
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

        let tracked = Mutex::new(HashMap::new());
        assert_eq!(
            handle_client_message(raw.as_bytes(), &tracked, &map, CachedDocMode::Suppress),
            ClientForward::Drop
        );
        match handle_client_message(
            raw.as_bytes(),
            &tracked,
            &map,
            CachedDocMode::RewriteToArchive,
        ) {
            ClientForward::Rewritten(msg) => {
                assert_eq!(msg["params"]["textDocument"]["uri"], jar_uri);
            }
            other => panic!("expected Rewritten, got {other:?}"),
        }
        assert!(tracked.lock().unwrap().is_empty());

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
        let tracked = Mutex::new(HashMap::new());

        // 1. Client asks for definition from workspace file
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
                &tracked,
                &map,
                CachedDocMode::RewriteToArchive
            ),
            ClientForward::Raw
        );

        // 2. Server responds with jar:// location -> proxy extracts and rewrites to file://
        let def_resp = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "result": [{"uri": jar_uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 7}}}]
        }));
        let cached_uri = match handle_server_message(def_resp.as_bytes(), &tracked, &map) {
            ServerForward::Rewritten(msg) => msg["result"][0]["uri"].as_str().unwrap().to_string(),
            other => panic!("expected Rewritten, got {other:?}"),
        };
        assert!(cached_uri.starts_with("file://"));

        // 3. Client sends hover on the cached file:// -> proxy rewrites back to jar://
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
            &tracked,
            &map,
            CachedDocMode::RewriteToArchive,
        ) {
            ClientForward::Rewritten(msg) => {
                assert_eq!(msg["params"]["textDocument"]["uri"], jar_uri);
            }
            other => panic!("expected Rewritten hover, got {other:?}"),
        }

        // 4. Client sends nested definition on cached file:// -> proxy tracks id AND rewrites to jar://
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
            &tracked,
            &map,
            CachedDocMode::RewriteToArchive,
        ) {
            ClientForward::Rewritten(msg) => {
                assert_eq!(msg["params"]["textDocument"]["uri"], jar_uri);
            }
            other => panic!("expected Rewritten nested definition, got {other:?}"),
        }
        assert_eq!(
            tracked.lock().unwrap().get(&json!(12)),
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
        let tracked = Mutex::new(HashMap::new());

        // Client sends definition with id=1
        let def_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "textDocument/definition",
            "params": {"textDocument": {"uri": "file:///workspace/Main.kt"}, "position": {"line": 0, "character": 0}}
        }));
        assert_eq!(
            handle_client_message(def_req.as_bytes(), &tracked, &map, CachedDocMode::RewriteToArchive),
            ClientForward::Raw
        );

        // Server sends its OWN request with colliding id=1 before answering definition
        let srv_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "window/workDoneProgress/create",
            "params": {"token": "idx-1"}
        }));
        assert_eq!(
            handle_server_message(srv_req.as_bytes(), &tracked, &map),
            ServerForward::Raw
        );

        // Server now replies to client's id=1 definition -> must STILL be rewritten!
        let def_resp = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": [{"uri": jar_uri}]
        }));
        match handle_server_message(def_resp.as_bytes(), &tracked, &map) {
            ServerForward::Rewritten(msg) => {
                assert!(msg["result"][0]["uri"].as_str().unwrap().starts_with("file://"));
            }
            other => panic!("expected Rewritten after colliding server request, got {other:?}"),
        }

        cleanup_dir(&root);
    }
}

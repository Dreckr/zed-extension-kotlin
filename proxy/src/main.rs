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
mod bridge;
mod commands;
mod dap_relay;
mod decompile;
mod lsp;
mod monorepo;
mod output;
mod pending;
mod platform;
mod resolve;
mod test_runner;
mod uri_map;

use bridge::BridgeServer;
use commands::{
    augment_initialize_response, extract_workspace_root, inject_code_actions,
    is_proxy_code_action_resolve, should_inject_code_actions, translate_server_notification,
    CommandRunner, NotificationTranslation, ProxyCommand,
};
use decompile::{ActiveRewrites, DecompileCoordinator, Priority, RewriteJob, SharedStdin};
use lsp::{contains_subslice, encode_lsp, parse_lsp_content, raw_has_id, write_raw, LspReader};
use monorepo::MonorepoManager;
use output::Output;
use pending::{PendingResponses, PROXY_ID_PREFIX};
use platform::spawn_parent_monitor;
use resolve::{
    collect_decompile_uris, response_rewrite_kind, rewrite_request_uris, rewrite_response,
    route_notification, CachedDocMode, NotificationAction, ResponseRewriteKind,
};
use serde_json::{json, Value};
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
    code_actions_enabled: bool,
    workspace_root: Arc<Mutex<Option<String>>>,
    monorepo: Option<MonorepoManager>,
    job_counter: AtomicU64,
    pending: Arc<PendingResponses>,
    uri_map: UriMap,
}

impl ProxyState {
    #[cfg(test)]
    fn new(pending: Arc<PendingResponses>, uri_map: UriMap) -> Self {
        Self::with_code_actions(pending, uri_map, false)
    }

    fn with_code_actions(
        pending: Arc<PendingResponses>,
        uri_map: UriMap,
        code_actions_enabled: bool,
    ) -> Self {
        Self {
            tracked: Mutex::new(HashMap::new()),
            initialize_id: Mutex::new(None),
            decompile_supported: AtomicBool::new(true),
            code_actions_enabled,
            workspace_root: Arc::new(Mutex::new(None)),
            monorepo: None,
            job_counter: AtomicU64::new(1),
            pending,
            uri_map,
        }
    }

    fn with_monorepo(mut self, monorepo: MonorepoManager) -> Self {
        self.monorepo = Some(monorepo);
        self
    }

    fn needs_server_response_parse(&self, raw: &[u8]) -> bool {
        if contains_subslice(raw, b"intellij/importLog")
            || contains_subslice(raw, b"intellij/buildOutput")
        {
            return true;
        }
        if self.monorepo.as_ref().is_some_and(MonorepoManager::is_active)
            && contains_subslice(raw, b"window/showMessage")
        {
            return true;
        }
        if !raw_has_id(raw) {
            return false;
        }
        contains_subslice(raw, PROXY_ID_PREFIX.as_bytes())
            || self.initialize_id.lock().unwrap().is_some()
            || !self.tracked.lock().unwrap().is_empty()
    }
}

#[derive(Debug, PartialEq)]
enum ClientAction {
    Raw,
    Rewritten(Value),
    Drop,
    ImmediateResponse(Value),
    ProxyCommand {
        request_id: Value,
        command: ProxyCommand,
    },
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
    let monorepo_active = state
        .monorepo
        .as_ref()
        .is_some_and(MonorepoManager::is_active);
    let maybe_did_open = monorepo_active && contains_subslice(raw, b"textDocument/didOpen");
    if !maybe_request && !maybe_cached && !maybe_cancel && !maybe_did_open {
        return ClientAction::Raw;
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return ClientAction::Raw;
    };

    if let Some(id) = msg.get("id").cloned() {
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            if method == "initialize" {
                *state.initialize_id.lock().unwrap() = Some(id);
                if let Some(params) = msg.get("params") {
                    if let Some(root) = extract_workspace_root(params) {
                        *state.workspace_root.lock().unwrap() = Some(root);
                    }
                    if let Some(monorepo) = &state.monorepo {
                        monorepo.configure_from_initialize(params);
                    }
                }
            } else if state.code_actions_enabled && method == "textDocument/codeAction" {
                if should_inject_code_actions(&msg) {
                    state
                        .tracked
                        .lock()
                        .unwrap()
                        .insert(id, ResponseRewriteKind::CodeActions);
                }
            } else if state.code_actions_enabled
                && method == "codeAction/resolve"
                && is_proxy_code_action_resolve(&msg)
            {
                let result = msg.get("params").cloned().unwrap_or(Value::Null);
                return ClientAction::ImmediateResponse(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                }));
            } else if state.code_actions_enabled && method == "workspace/executeCommand" {
                if let Some(cmd) = msg
                    .pointer("/params/command")
                    .and_then(Value::as_str)
                    .and_then(ProxyCommand::from_id)
                {
                    return ClientAction::ProxyCommand {
                        request_id: id,
                        command: cmd,
                    };
                }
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

    if monorepo_active
        && msg.get("method").and_then(Value::as_str) == Some("textDocument/didOpen")
    {
        if let Some(uri) = msg
            .pointer("/params/textDocument/uri")
            .and_then(Value::as_str)
        {
            if !state.uri_map.is_cached_file_uri(uri) {
                if let Some(monorepo) = &state.monorepo {
                    monorepo.note_opened_uri(uri);
                }
            }
        }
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
    if !state.needs_server_response_parse(raw) {
        return ServerAction::Raw;
    }

    let Some(mut msg) = parse_lsp_content(raw) else {
        return ServerAction::Raw;
    };

    // Server-to-client requests/notifications carry `"method"` (requests also carry `"id"`
    // in an independent namespace; never evict a client request with the same ID).
    if msg.get("method").is_some() {
        if msg.get("id").is_none() {
            if let Some(downgraded) = state
                .monorepo
                .as_ref()
                .and_then(|m| m.maybe_downgrade_show_message(&msg))
            {
                return ServerAction::Rewritten(downgraded);
            }
            if let Some(translation) = translate_server_notification(&msg) {
                return match translation {
                    NotificationTranslation::Log(log_msg) => ServerAction::Rewritten(log_msg),
                    NotificationTranslation::Suppress => ServerAction::Consumed,
                };
            }
        }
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
            if state.code_actions_enabled && augment_initialize_response(&mut msg) {
                return ServerAction::Rewritten(msg);
            }
            return ServerAction::Raw;
        }
    }

    let Some(kind) = state.tracked.lock().unwrap().remove(&id) else {
        return ServerAction::Raw;
    };

    if kind == ResponseRewriteKind::CodeActions {
        return if inject_code_actions(&mut msg) {
            ServerAction::Rewritten(msg)
        } else {
            ServerAction::Raw
        };
    }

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

fn parse_code_actions_flag(val: Option<&str>) -> bool {
    val.is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

fn code_actions_enabled() -> bool {
    parse_code_actions_flag(env::var("KOTLIN_LSP_PROXY_CODE_ACTIONS").ok().as_deref())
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
    let monorepo = MonorepoManager::new(
        Arc::clone(&shared_stdin),
        Arc::clone(&pending),
        output.clone(),
    );
    let state = Arc::new(
        ProxyState::with_code_actions(
            Arc::clone(&pending),
            uri_map.clone(),
            code_actions_enabled(),
        )
        .with_monorepo(monorepo.clone()),
    );
    let decompile = DecompileCoordinator::new(
        Arc::clone(&shared_stdin),
        Arc::clone(&pending),
        uri_map.clone(),
        output.clone(),
        active,
    );
    let command_runner = CommandRunner::new(
        Arc::clone(&shared_stdin),
        Arc::clone(&pending),
        uri_map.clone(),
        output.clone(),
        Arc::clone(&state.workspace_root),
    )
    .with_monorepo(monorepo.clone());
    let bridge = env::var("KOTLIN_LSP_PROXY_BRIDGE_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|path| {
            match BridgeServer::start(
                std::path::PathBuf::from(&path),
                Arc::clone(&shared_stdin),
                Arc::clone(&pending),
                uri_map,
            ) {
                Ok(b) => {
                    lsp_info!("kotlin-lsp-proxy HTTP bridge listening on 127.0.0.1:{}", b.port());
                    Some(b)
                }
                Err(err) => {
                    lsp_error!("Failed to start HTTP bridge at {path}: {err}");
                    None
                }
            }
        });
    let mode = cached_doc_mode();

    // --- Thread 1: Zed stdin -> kotlin-lsp stdin ---
    let stdin_writer = Arc::clone(&shared_stdin);
    let alive_in = Arc::clone(&alive);
    let client_eof_in = Arc::clone(&client_eof);
    let state_in = Arc::clone(&state);
    let decompile_in = decompile.clone();
    let commands_in = command_runner.clone();
    let output_in = output.clone();
    thread::spawn(move || {
        let stdin = io::stdin().lock();
        let mut reader = LspReader::new(BufReader::new(stdin));
        while alive_in.load(Ordering::Relaxed) {
            match reader.read_message() {
                Ok(Some(raw)) => {
                    let action = handle_client_message(
                        &raw,
                        &state_in,
                        |id| decompile_in.cancel_request(id) || commands_in.cancel_request(id),
                        mode,
                    );
                    let write_res = match action {
                        ClientAction::Raw => write_shared_stdin(&stdin_writer, &raw),
                        ClientAction::Rewritten(msg) => {
                            let encoded = encode_lsp(&msg);
                            write_shared_stdin(&stdin_writer, encoded.as_bytes())
                        }
                        ClientAction::Drop => Ok(()),
                        ClientAction::ImmediateResponse(resp) => {
                            output_in.send_value(&resp);
                            Ok(())
                        }
                        ClientAction::ProxyCommand {
                            request_id,
                            command,
                        } => {
                            commands_in.execute(request_id, command);
                            Ok(())
                        }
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
    if let Some(bridge_server) = bridge {
        bridge_server.shutdown();
    }
    decompile.shutdown();
    command_runner.shutdown();
    monorepo.shutdown();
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

    #[test]
    fn code_actions_disabled_by_default_and_opt_in_enables_injection_and_resolve() {
        let map = UriMap::new(std::env::temp_dir().join("kotlin-lsp-main-ca"));

        // Default (code_actions_enabled = false): initialize and codeAction pass through untouched
        let disabled = ProxyState::new(Arc::new(PendingResponses::new()), map.clone());
        let init_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"rootUri": "file:///work/proj"}
        }));
        handle_client_message(init_req.as_bytes(), &disabled, |_| false, CachedDocMode::RewriteToArchive);
        let init_resp = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"capabilities": {"executeCommandProvider": {"commands": ["decompile"]}}}
        }));
        assert!(matches!(
            handle_server_message(init_resp.as_bytes(), &disabled),
            ServerAction::Raw
        ));
        let ca_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/codeAction",
            "params": {"textDocument": {"uri": "file:///work/proj/Main.kt"}, "range": {}, "context": {"diagnostics": []}}
        }));
        handle_client_message(ca_req.as_bytes(), &disabled, |_| false, CachedDocMode::RewriteToArchive);
        assert!(disabled.tracked.lock().unwrap().is_empty());
        let disabled_resolve = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 98,
            "method": "codeAction/resolve",
            "params": {"title": "Kotlin LSP: Reimport Project", "command": {"command": "kotlin-lsp-proxy.reimportProject"}}
        }));
        assert_eq!(
            handle_client_message(disabled_resolve.as_bytes(), &disabled, |_| false, CachedDocMode::RewriteToArchive),
            ClientAction::Raw
        );
        let disabled_exec = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "workspace/executeCommand",
            "params": {"command": "kotlin-lsp-proxy.reimportProject", "arguments": []}
        }));
        assert_eq!(
            handle_client_message(disabled_exec.as_bytes(), &disabled, |_| false, CachedDocMode::RewriteToArchive),
            ClientAction::Raw
        );

        // Opt-in enabled (code_actions_enabled = true)
        let enabled = ProxyState::with_code_actions(Arc::new(PendingResponses::new()), map, true);
        handle_client_message(init_req.as_bytes(), &enabled, |_| false, CachedDocMode::RewriteToArchive);
        assert_eq!(
            enabled.workspace_root.lock().unwrap().as_deref(),
            Some("/work/proj")
        );
        match handle_server_message(init_resp.as_bytes(), &enabled) {
            ServerAction::Rewritten(msg) => {
                let cmds = msg
                    .pointer("/result/capabilities/executeCommandProvider/commands")
                    .and_then(Value::as_array)
                    .unwrap();
                assert!(cmds.contains(&json!("kotlin-lsp-proxy.reimportProject")));
                assert!(cmds.contains(&json!("decompile")));
            }
            _ => panic!("expected augmented initialize response"),
        }

        // Unfiltered textDocument/codeAction -> tracked and injected
        handle_client_message(ca_req.as_bytes(), &enabled, |_| false, CachedDocMode::RewriteToArchive);
        let ca_resp = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": [{"title": "Organize imports"}]
        }));
        match handle_server_message(ca_resp.as_bytes(), &enabled) {
            ServerAction::Rewritten(msg) => {
                assert_eq!(msg["result"].as_array().unwrap().len(), 6);
            }
            _ => panic!("expected injected code actions"),
        }

        // Filtered organizeImports -> NOT tracked
        let org_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/codeAction",
            "params": {"textDocument": {"uri": "file:///work/proj/Main.kt"}, "range": {}, "context": {"diagnostics": [], "only": ["source.organizeImports"]}}
        }));
        handle_client_message(org_req.as_bytes(), &enabled, |_| false, CachedDocMode::RewriteToArchive);
        assert!(enabled.tracked.lock().unwrap().is_empty());

        // codeAction/resolve on synthetic proxy action -> ImmediateResponse
        let resolve_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "codeAction/resolve",
            "params": {"title": "Kotlin LSP: Reimport Project", "command": {"command": "kotlin-lsp-proxy.reimportProject"}}
        }));
        match handle_client_message(resolve_req.as_bytes(), &enabled, |_| false, CachedDocMode::RewriteToArchive) {
            ClientAction::ImmediateResponse(resp) => {
                assert_eq!(resp["id"], json!(4));
                assert_eq!(resp["result"]["command"]["command"], "kotlin-lsp-proxy.reimportProject");
            }
            other => panic!("expected ImmediateResponse, got {other:?}"),
        }

        // workspace/executeCommand on proxy command -> ProxyCommand
        let exec_req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "workspace/executeCommand",
            "params": {"command": "kotlin-lsp-proxy.reimportProject", "arguments": []}
        }));
        assert_eq!(
            handle_client_message(exec_req.as_bytes(), &enabled, |_| false, CachedDocMode::RewriteToArchive),
            ClientAction::ProxyCommand {
                request_id: json!(5),
                command: commands::ProxyCommand::ReimportProject
            }
        );
    }

    #[test]
    fn translates_import_log_and_build_output_in_server_handler() {
        let state = ProxyState::new(
            Arc::new(PendingResponses::new()),
            UriMap::new(std::env::temp_dir().join("kotlin-lsp-main-log")),
        );

        let import_msg = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "intellij/importLog",
            "params": {"type": 3, "message": "Gradle sync done"}
        }));
        match handle_server_message(import_msg.as_bytes(), &state) {
            ServerAction::Rewritten(msg) => {
                assert_eq!(msg["method"], "window/logMessage");
                assert_eq!(msg["params"]["message"], "[import] Gradle sync done");
            }
            _ => panic!("expected Rewritten logMessage"),
        }

        let blank_build = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "intellij/buildOutput",
            "params": {"line": "   ", "category": "stdout"}
        }));
        assert!(matches!(
            handle_server_message(blank_build.as_bytes(), &state),
            ServerAction::Consumed
        ));
    }

    #[test]
    fn zero_parse_fast_path_skips_json_parsing_for_untracked_responses() {
        let state = ProxyState::new(
            Arc::new(PendingResponses::new()),
            UriMap::new(std::env::temp_dir().join("kotlin-lsp-main-fast")),
        );

        // Deliberately invalid JSON body containing `"id"` when nothing is tracked:
        // verifies fast path returns Raw without invoking JSON parsing.
        let body = b"{\"jsonrpc\":\"2.0\",\"id\":999,INVALID_JSON}";
        let raw = format!("Content-Length: {}\r\n\r\n{}", body.len(), String::from_utf8_lossy(body));
        assert!(matches!(
            handle_server_message(raw.as_bytes(), &state),
            ServerAction::Raw
        ));
        assert!(!state.needs_server_response_parse(raw.as_bytes()));

        // Positive cases: proxy ID, bridged notifications, initialize_id, and tracked requests must parse
        let proxy_resp = encode_lsp(&json!({"jsonrpc":"2.0","id":"kotlin-lsp-proxy-1","result":null}));
        assert!(state.needs_server_response_parse(proxy_resp.as_bytes()));
        let import_notif = encode_lsp(&json!({"jsonrpc":"2.0","method":"intellij/importLog","params":{"message":"hi"}}));
        assert!(state.needs_server_response_parse(import_notif.as_bytes()));
        let build_notif = encode_lsp(&json!({"jsonrpc":"2.0","method":"intellij/buildOutput","params":{"line":"ok"}}));
        assert!(state.needs_server_response_parse(build_notif.as_bytes()));

        *state.initialize_id.lock().unwrap() = Some(json!(1));
        assert!(state.needs_server_response_parse(raw.as_bytes()));
        *state.initialize_id.lock().unwrap() = None;

        state.tracked.lock().unwrap().insert(json!(999), ResponseRewriteKind::Locations);
        assert!(state.needs_server_response_parse(raw.as_bytes()));

        // Env flag parsing
        assert!(!parse_code_actions_flag(None));
        assert!(!parse_code_actions_flag(Some("")));
        assert!(!parse_code_actions_flag(Some("0")));
        assert!(!parse_code_actions_flag(Some("false")));
        assert!(parse_code_actions_flag(Some("1")));
        assert!(parse_code_actions_flag(Some("true")));
        assert!(parse_code_actions_flag(Some(" TRUE ")));
    }

    #[test]
    fn monorepo_integration_activates_on_empty_root_downgrades_toast_and_reloads_on_did_open() {
        let dir = std::env::temp_dir().join(format!("kotlin-main-mono-{}", std::process::id()));
        cleanup_dir(&dir);
        let svc = dir.join("svc-a");
        std::fs::create_dir_all(svc.join("src/main/kotlin")).unwrap();
        std::fs::write(svc.join("settings.gradle.kts"), "").unwrap();
        let file = svc.join("src/main/kotlin/App.kt");
        std::fs::write(&file, "fun main() {}").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        struct TxWriter(std::sync::mpsc::Sender<Vec<u8>>);
        impl std::io::Write for TxWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.send(buf.to_vec());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let shared_stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(TxWriter(tx)))));
        let pending = Arc::new(PendingResponses::new());
        let output = Output::start_with_writer(Box::new(std::io::sink()));
        let monorepo = MonorepoManager::with_timings(
            shared_stdin,
            Arc::clone(&pending),
            output.clone(),
            Duration::from_millis(30),
            Duration::from_secs(5),
        );
        let state = ProxyState::new(Arc::clone(&pending), UriMap::new(dir.join("cache")))
            .with_monorepo(monorepo.clone());

        let init = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{"uri": uri_map::path_to_file_uri(&dir), "name": "mono"}]
            }
        }));
        assert!(matches!(
            handle_client_message(init.as_bytes(), &state, |_| false, CachedDocMode::RewriteToArchive),
            ClientAction::Raw
        ));
        assert!(monorepo.is_active());

        // Server's "Project import skipped..." showMessage is downgraded to logMessage
        let skipped = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": {
                "type": 3,
                "message": "Project import skipped for file:///mono: no supported build system found in the project root"
            }
        }));
        match handle_server_message(skipped.as_bytes(), &state) {
            ServerAction::Rewritten(msg) => assert_eq!(msg["method"], "window/logMessage"),
            _ => panic!("expected downgraded logMessage"),
        }

        // Opening App.kt inside svc-a forwards didOpen raw AND triggers reloadWorkspace for svc-a
        let did_open = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri_map::path_to_file_uri(&file),
                    "languageId": "kotlin",
                    "version": 1,
                    "text": "fun main() {}"
                }
            }
        }));
        assert!(matches!(
            handle_client_message(
                did_open.as_bytes(),
                &state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        ));

        let chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let mut reader = LspReader::new(std::io::Cursor::new(chunk));
        let raw_req = reader.read_message().unwrap().unwrap();
        let req = parse_lsp_content(&raw_req).unwrap();
        assert_eq!(req["method"], "intellij/reloadWorkspace");
        assert_eq!(
            req["params"]["initializationOptions"]["projects"][0]["type"],
            "gradle"
        );
        let id = req["id"].as_str().unwrap().to_string();
        pending.complete(&id, json!({"jsonrpc": "2.0", "id": id, "result": null}));

        // Cached file didOpen must be ignored by monorepo discovery (even if under cache dir)
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(cache_dir.join("sub")).unwrap();
        std::fs::write(cache_dir.join("settings.gradle.kts"), "").unwrap();
        let cached_file = cache_dir.join("sub/Decompiled.kt");
        std::fs::write(&cached_file, "class Decompiled").unwrap();
        let cached_did_open = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri_map::path_to_file_uri(&cached_file),
                    "languageId": "kotlin",
                    "version": 1,
                    "text": "class Decompiled"
                }
            }
        }));
        let _ = handle_client_message(
            cached_did_open.as_bytes(),
            &state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );
        // Should still have only the 1 discovered project (svc-a), not cache_dir
        let rp = monorepo.reload_params().unwrap();
        assert_eq!(
            rp["initializationOptions"]["projects"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        // Inactive MonorepoManager preserves zero-parse fast path on showMessage and didOpen
        let repo_dir = dir.join("normal-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(repo_dir.join("settings.gradle.kts"), "").unwrap();
        let inactive_mono = MonorepoManager::new(
            Arc::new(Mutex::new(None)),
            Arc::clone(&pending),
            output.clone(),
        );
        let inactive_state = ProxyState::new(Arc::clone(&pending), UriMap::new(dir.join("cache2")))
            .with_monorepo(inactive_mono.clone());
        let init_normal = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "workspaceFolders": [{"uri": uri_map::path_to_file_uri(&repo_dir), "name": "repo"}]
            }
        }));
        let _ = handle_client_message(
            init_normal.as_bytes(),
            &inactive_state,
            |_| false,
            CachedDocMode::RewriteToArchive,
        );
        *inactive_state.initialize_id.lock().unwrap() = None;
        assert!(!inactive_mono.is_active());
        assert!(!inactive_state.needs_server_response_parse(skipped.as_bytes()));
        // Deliberately invalid JSON containing textDocument/didOpen stays Raw without parsing
        let bad_did_open = b"Content-Length: 42\r\n\r\n{\"method\":\"textDocument/didOpen\",INVALID!}";
        assert!(matches!(
            handle_client_message(
                bad_did_open,
                &inactive_state,
                |_| false,
                CachedDocMode::RewriteToArchive
            ),
            ClientAction::Raw
        ));

        monorepo.shutdown();
        inactive_mono.shutdown();
        output.shutdown();
        cleanup_dir(&dir);
    }
}

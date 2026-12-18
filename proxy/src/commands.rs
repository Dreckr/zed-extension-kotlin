//! Opt-in proxy-bridged IDE commands (`Kotlin LSP: ...`) and custom server log translation.

#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

use crate::{
    decompile::SharedStdin,
    lsp::{encode_lsp, write_raw},
    monorepo::MonorepoManager,
    output::Output,
    pending::PendingResponses,
    resolve::uri_to_path,
    uri_map::UriMap,
};

pub const CODE_ACTION_KIND: &str = "source.kotlinLsp";

const REIMPORT_TIMEOUT: Duration = Duration::from_secs(120);
const BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const EXPORT_TIMEOUT: Duration = Duration::from_secs(30);
const STATUS_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyCommand {
    ReimportProject,
    BuildProject,
    ExportWorkspace,
    ClearSourceCache,
    ServerStatus,
}

pub const ALL_COMMANDS: &[ProxyCommand] = &[
    ProxyCommand::ReimportProject,
    ProxyCommand::BuildProject,
    ProxyCommand::ExportWorkspace,
    ProxyCommand::ClearSourceCache,
    ProxyCommand::ServerStatus,
];

impl ProxyCommand {
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "kotlin-lsp-proxy.reimportProject" => Some(Self::ReimportProject),
            "kotlin-lsp-proxy.buildProject" => Some(Self::BuildProject),
            "kotlin-lsp-proxy.exportWorkspace" => Some(Self::ExportWorkspace),
            "kotlin-lsp-proxy.clearSourceCache" => Some(Self::ClearSourceCache),
            "kotlin-lsp-proxy.serverStatus" => Some(Self::ServerStatus),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::ReimportProject => "kotlin-lsp-proxy.reimportProject",
            Self::BuildProject => "kotlin-lsp-proxy.buildProject",
            Self::ExportWorkspace => "kotlin-lsp-proxy.exportWorkspace",
            Self::ClearSourceCache => "kotlin-lsp-proxy.clearSourceCache",
            Self::ServerStatus => "kotlin-lsp-proxy.serverStatus",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::ReimportProject => "Kotlin LSP: Reimport Project",
            Self::BuildProject => "Kotlin LSP: Build Project",
            Self::ExportWorkspace => "Kotlin LSP: Export Workspace (workspace.json)",
            Self::ClearSourceCache => "Kotlin LSP: Clear Decompiled Source Cache",
            Self::ServerStatus => "Kotlin LSP: Server Status",
        }
    }

    fn default_timeout(self) -> Duration {
        match self {
            Self::ReimportProject => REIMPORT_TIMEOUT,
            Self::BuildProject => BUILD_TIMEOUT,
            Self::ExportWorkspace => EXPORT_TIMEOUT,
            Self::ServerStatus => STATUS_TIMEOUT,
            Self::ClearSourceCache => Duration::from_secs(10),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum NotificationTranslation {
    Log(Value),
    Suppress,
}

pub fn extract_workspace_root(init_params: &Value) -> Option<String> {
    if let Some(uri) = init_params
        .pointer("/workspaceFolders/0/uri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(uri_to_path(uri));
    }
    if let Some(uri) = init_params
        .get("rootUri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(uri_to_path(uri));
    }
    init_params
        .get("rootPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn augment_initialize_response(msg: &mut Value) -> bool {
    let Some(caps) = msg
        .pointer_mut("/result/capabilities")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };

    let provider = caps
        .entry("executeCommandProvider".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !provider.is_object() {
        *provider = Value::Object(Map::new());
    }
    let Some(provider_obj) = provider.as_object_mut() else {
        return false;
    };

    let cmds_val = provider_obj
        .entry("commands".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !cmds_val.is_array() {
        *cmds_val = Value::Array(Vec::new());
    }
    let Some(cmds) = cmds_val.as_array_mut() else {
        return false;
    };

    let mut mutated = false;
    for cmd in ALL_COMMANDS {
        let id = cmd.id();
        if !cmds.iter().any(|v| v.as_str() == Some(id)) {
            cmds.push(Value::String(id.to_string()));
            mutated = true;
        }
    }
    mutated
}

pub fn should_inject_code_actions(req: &Value) -> bool {
    match req.pointer("/params/context/only") {
        None | Some(Value::Null) => true,
        Some(Value::Array(only)) if only.is_empty() => true,
        Some(Value::Array(only)) => only
            .iter()
            .any(|v| v.as_str() == Some(CODE_ACTION_KIND)),
        _ => false,
    }
}

pub fn inject_code_actions(resp: &mut Value) -> bool {
    if resp.get("error").is_some() {
        return false;
    }

    let Some(result) = resp.get_mut("result") else {
        return false;
    };

    if result.is_null() {
        *result = Value::Array(Vec::new());
    }

    let Some(arr) = result.as_array_mut() else {
        return false;
    };

    for cmd in ALL_COMMANDS {
        arr.push(json!({
            "title": cmd.title(),
            "kind": CODE_ACTION_KIND,
            "command": {
                "title": cmd.title(),
                "command": cmd.id(),
                "arguments": []
            }
        }));
    }
    true
}

pub fn is_proxy_code_action_resolve(req: &Value) -> bool {
    req.pointer("/params/command/command")
        .and_then(Value::as_str)
        .and_then(ProxyCommand::from_id)
        .is_some()
}

pub fn translate_server_notification(msg: &Value) -> Option<NotificationTranslation> {
    let method = msg.get("method").and_then(Value::as_str)?;
    let params = msg.get("params")?;

    match method {
        "intellij/importLog" => {
            let text = params
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Some(NotificationTranslation::Suppress);
            }
            let msg_type = params
                .get("type")
                .and_then(Value::as_i64)
                .filter(|t| (1..=4).contains(t))
                .unwrap_or(3);
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {
                    "type": msg_type,
                    "message": format!("[import] {text}")
                }
            })))
        }
        "intellij/buildOutput" => {
            let text = params
                .get("line")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    params
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("");
            if text.is_empty() {
                return Some(NotificationTranslation::Suppress);
            }
            let category = params
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg_type = if category.eq_ignore_ascii_case("stderr")
                || category.eq_ignore_ascii_case("error")
            {
                1
            } else if category.eq_ignore_ascii_case("warn")
                || category.eq_ignore_ascii_case("warning")
            {
                2
            } else {
                3
            };
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {
                    "type": msg_type,
                    "message": format!("[build] {text}")
                }
            })))
        }
        _ => None,
    }
}

pub fn format_server_status(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(pid) = result.get("pid").and_then(Value::as_u64) {
        parts.push(format!("PID {pid}"));
    }
    if let Some(uptime_ms) = result.get("uptimeMs").and_then(Value::as_u64) {
        parts.push(format!("uptime {}s", uptime_ms / 1000));
    }
    match (
        result.get("heapUsedBytes").and_then(Value::as_u64),
        result.get("heapMaxBytes").and_then(Value::as_u64),
    ) {
        (Some(used), Some(max)) => {
            parts.push(format!("heap {}/{} MiB", bytes_to_mib(used), bytes_to_mib(max)));
        }
        (Some(used), None) => {
            parts.push(format!("heap {} MiB", bytes_to_mib(used)));
        }
        _ => {}
    }
    if let Some(rss) = result.get("rssBytes").and_then(Value::as_u64) {
        parts.push(format!("RSS {} MiB", bytes_to_mib(rss)));
    }
    if let Some(threads) = result.get("threadCount").and_then(Value::as_u64) {
        parts.push(format!("{threads} threads"));
    }

    if parts.is_empty() {
        "Kotlin LSP: running".to_string()
    } else {
        format!("Kotlin LSP: {}", parts.join(", "))
    }
}

fn bytes_to_mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

struct RunnerLifecycle {
    shutdown: bool,
    handles: Vec<thread::JoinHandle<()>>,
}

#[derive(Clone)]
pub struct CommandRunner {
    stdin: SharedStdin,
    pending: Arc<PendingResponses>,
    uri_map: UriMap,
    output: Output,
    workspace_root: Arc<Mutex<Option<String>>>,
    monorepo: Option<MonorepoManager>,
    active: Arc<Mutex<HashMap<Value, Option<String>>>>,
    lifecycle: Arc<Mutex<RunnerLifecycle>>,
    timeout_override: Option<Duration>,
}

impl CommandRunner {
    pub fn new(
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        uri_map: UriMap,
        output: Output,
        workspace_root: Arc<Mutex<Option<String>>>,
    ) -> Self {
        Self {
            stdin,
            pending,
            uri_map,
            output,
            workspace_root,
            monorepo: None,
            active: Arc::new(Mutex::new(HashMap::new())),
            lifecycle: Arc::new(Mutex::new(RunnerLifecycle {
                shutdown: false,
                handles: Vec::new(),
            })),
            timeout_override: None,
        }
    }

    pub fn with_monorepo(mut self, monorepo: MonorepoManager) -> Self {
        self.monorepo = Some(monorepo);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout_override = Some(timeout);
        self
    }

    fn is_shutdown(&self) -> bool {
        self.lifecycle.lock().unwrap().shutdown
    }

    pub fn execute(&self, request_id: Value, command: ProxyCommand) {
        let mut lc = self.lifecycle.lock().unwrap();
        if lc.shutdown {
            drop(lc);
            self.reply_err(&request_id, -32603, "kotlin-lsp-proxy is shutting down");
            return;
        }

        self.active
            .lock()
            .unwrap()
            .insert(request_id.clone(), None);

        let runner = self.clone();
        let id_for_worker = request_id.clone();
        let builder = thread::Builder::new().name("kotlin-lsp-proxy-cmd".to_string());
        if let Ok(handle) = builder.spawn(move || {
            runner.run_command(id_for_worker, command);
        }) {
            lc.handles.retain(|h| !h.is_finished());
            lc.handles.push(handle);
        } else {
            drop(lc);
            if self.active.lock().unwrap().remove(&request_id).is_some() {
                self.reply_err(&request_id, -32603, "Failed to spawn command worker");
            }
        }
    }

    pub fn cancel_request(&self, request_id: &Value) -> bool {
        let Some(maybe_proxy_id) = self.active.lock().unwrap().remove(request_id) else {
            return false;
        };

        if let Some(proxy_id) = maybe_proxy_id {
            self.pending.remove(&proxy_id);
            self.send_server_cancel(&proxy_id);
        }

        self.reply_err(request_id, -32800, "Request cancelled");
        true
    }

    pub fn shutdown(&self) {
        let handles: Vec<_> = {
            let mut lc = self.lifecycle.lock().unwrap();
            lc.shutdown = true;
            lc.handles.drain(..).collect()
        };
        self.pending.clear();
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn send_server_cancel(&self, proxy_id: &str) {
        let cancel_notif = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": {"id": proxy_id}
        }));
        let _ = crate::write_shared_stdin(&self.stdin, cancel_notif.as_bytes());
    }

    fn run_command(&self, request_id: Value, command: ProxyCommand) {
        match command {
            ProxyCommand::ClearSourceCache => {
                if self.is_shutdown() {
                    if self.active.lock().unwrap().remove(&request_id).is_some() {
                        self.reply_err(&request_id, -32603, "kotlin-lsp-proxy is shutting down");
                    }
                    return;
                }
                let res = self.uri_map.clear_cache();
                if self.is_shutdown() || self.active.lock().unwrap().remove(&request_id).is_none() {
                    return;
                }
                match res {
                    Ok(count) => {
                        let msg = format!("Kotlin LSP: cleared {count} cached source file(s)");
                        self.notify(3, &msg);
                        self.reply_ok(&request_id);
                    }
                    Err(err) => {
                        let msg = format!("Kotlin LSP: failed to clear source cache: {err}");
                        self.notify(1, &msg);
                        self.reply_err(&request_id, -32603, &msg);
                    }
                }
            }
            ProxyCommand::ReimportProject => {
                let params = self
                    .monorepo
                    .as_ref()
                    .and_then(MonorepoManager::reload_params)
                    .unwrap_or_else(|| json!({}));
                self.run_server_command(
                    request_id,
                    command,
                    "intellij/reloadWorkspace",
                    params,
                    |_result| (3, "Kotlin LSP: workspace reimported".to_string()),
                );
            }
            ProxyCommand::BuildProject => {
                self.run_server_command(
                    request_id,
                    command,
                    "workspace/executeCommand",
                    json!({"command": "intellij.build", "arguments": []}),
                    |result| {
                        let is_unsupported = result
                            .get("unsupported")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                        if is_unsupported {
                            let reason = result
                                .get("reason")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("Build is not supported for this project");
                            (2, format!("Kotlin LSP: {reason}"))
                        } else {
                            (3, "Kotlin LSP: build finished".to_string())
                        }
                    },
                );
            }
            ProxyCommand::ExportWorkspace => {
                let root = self.workspace_root.lock().unwrap().clone();
                let Some(root) = root else {
                    if self.active.lock().unwrap().remove(&request_id).is_some() {
                        let msg = "Kotlin LSP: cannot export workspace (no workspace root known)";
                        self.notify(1, msg);
                        self.reply_err(&request_id, -32602, msg);
                    }
                    return;
                };
                let root_for_msg = root.clone();
                self.run_server_command(
                    request_id,
                    command,
                    "workspace/executeCommand",
                    json!({"command": "exportWorkspace", "arguments": [root]}),
                    move |_result| {
                        (
                            3,
                            format!("Kotlin LSP: exported workspace.json to {root_for_msg}"),
                        )
                    },
                );
            }
            ProxyCommand::ServerStatus => {
                self.run_server_command(
                    request_id,
                    command,
                    "intellij/serverStatus",
                    json!({}),
                    |result| (3, format_server_status(result)),
                );
            }
        }
    }

    fn run_server_command(
        &self,
        request_id: Value,
        command: ProxyCommand,
        method: &str,
        params: Value,
        on_success: impl FnOnce(&Value) -> (i64, String),
    ) {
        let (proxy_id, rx) = self.pending.register();
        if self.is_shutdown() {
            self.pending.remove(&proxy_id);
            if self.active.lock().unwrap().remove(&request_id).is_some() {
                self.reply_err(&request_id, -32603, "kotlin-lsp-proxy is shutting down");
            }
            return;
        }

        let req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": proxy_id,
            "method": method,
            "params": params
        }));

        // Lock `stdin` before `active` so a concurrent `cancel_request` (which drops
        // `active` before acquiring `stdin`) can never write `$/cancelRequest` before `req`.
        let write_result = {
            let mut stdin_guard = self.stdin.lock().unwrap();
            let registered = {
                let mut active = self.active.lock().unwrap();
                match active.get_mut(&request_id) {
                    Some(slot) => {
                        *slot = Some(proxy_id.clone());
                        true
                    }
                    None => false,
                }
            };
            if !registered {
                self.pending.remove(&proxy_id);
                return;
            }
            match stdin_guard.as_mut() {
                Some(w) => write_raw(&mut **w, req.as_bytes()),
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "child stdin closed",
                )),
            }
        };

        if let Err(err) = write_result {
            self.pending.remove(&proxy_id);
            if self.active.lock().unwrap().remove(&request_id).is_some() {
                let msg = format!("Kotlin LSP: failed to send {}: {err}", command.title());
                self.notify(1, &msg);
                self.reply_err(&request_id, -32603, &msg);
            }
            return;
        }

        let timeout = self.timeout_override.unwrap_or_else(|| command.default_timeout());
        let outcome = rx.recv_timeout(timeout);
        if outcome.is_err() {
            self.pending.remove(&proxy_id);
        }

        if self.active.lock().unwrap().remove(&request_id).is_none() {
            return;
        }

        match outcome {
            Ok(resp) => {
                if let Some(err) = resp.get("error") {
                    let err_msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Command failed");
                    let code = err
                        .get("code")
                        .and_then(Value::as_i64)
                        .unwrap_or(-32603);
                    let display = format!("Kotlin LSP: {} failed: {err_msg}", command.title());
                    self.notify(1, &display);
                    self.reply_err(&request_id, code, &display);
                } else {
                    let result = resp.get("result").unwrap_or(&Value::Null);
                    let (msg_type, display) = on_success(result);
                    self.notify(msg_type, &display);
                    self.reply_ok(&request_id);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.send_server_cancel(&proxy_id);
                let msg = format!("Kotlin LSP: {} timed out", command.title());
                self.notify(1, &msg);
                self.reply_err(&request_id, -32603, &msg);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let msg = format!("Kotlin LSP: {} aborted", command.title());
                self.reply_err(&request_id, -32603, &msg);
            }
        }
    }

    fn notify(&self, msg_type: i64, message: &str) {
        self.output.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": {"type": msg_type, "message": message}
        }));
        self.output.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage",
            "params": {"type": msg_type, "message": message}
        }));
    }

    fn reply_ok(&self, request_id: &Value) {
        self.output.send_value(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": null
        }));
    }

    fn reply_err(&self, request_id: &Value, code: i64, message: &str) {
        self.output.send_value(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": code, "message": message}
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::{parse_lsp_content, LspReader};
    use serde_json::json;
    use std::io::{self, Cursor, Write};
    use std::sync::mpsc;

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

    struct VecWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for VecWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn read_all_messages(bytes: &[u8]) -> Vec<Value> {
        let mut reader = LspReader::new(Cursor::new(bytes));
        let mut out = Vec::new();
        while let Ok(Some(raw)) = reader.read_message() {
            if let Some(v) = parse_lsp_content(&raw) {
                out.push(v);
            }
        }
        out
    }

    #[test]
    fn extracts_workspace_root_from_folders_root_uri_and_root_path() {
        assert_eq!(
            extract_workspace_root(&json!({
                "workspaceFolders": [{"uri": "file:///Users/Jane%20Doe/proj", "name": "proj"}],
                "rootUri": "file:///other"
            }))
            .as_deref(),
            Some("/Users/Jane Doe/proj")
        );
        assert_eq!(
            extract_workspace_root(&json!({"rootUri": "file:///work/app"})).as_deref(),
            Some("/work/app")
        );
        assert_eq!(
            extract_workspace_root(&json!({"rootPath": "/work/legacy"})).as_deref(),
            Some("/work/legacy")
        );
        assert_eq!(extract_workspace_root(&json!({})), None);
    }

    #[test]
    fn augments_initialize_capabilities_idempotently() {
        let mut resp = json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}});
        assert!(augment_initialize_response(&mut resp));
        let cmds = resp
            .pointer("/result/capabilities/executeCommandProvider/commands")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(cmds.len(), 5);
        assert!(cmds.contains(&json!("kotlin-lsp-proxy.reimportProject")));
        assert!(cmds.contains(&json!("kotlin-lsp-proxy.serverStatus")));

        // Second call is idempotent
        assert!(!augment_initialize_response(&mut resp));
        assert_eq!(
            resp.pointer("/result/capabilities/executeCommandProvider/commands")
                .and_then(Value::as_array)
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn filters_and_injects_code_actions_safely() {
        assert!(should_inject_code_actions(
            &json!({"params": {"context": {"diagnostics": []}}})
        ));
        assert!(should_inject_code_actions(
            &json!({"params": {"context": {"only": []}}})
        ));
        assert!(should_inject_code_actions(
            &json!({"params": {"context": {"only": ["source.kotlinLsp"]}}})
        ));
        assert!(should_inject_code_actions(
            &json!({"params": {"context": {"only": ["quickfix", "source.kotlinLsp"]}}})
        ));
        for only in [
            json!(["source.organizeImports"]),
            json!(["source.fixAll"]),
            json!(["quickfix"]),
            json!(["refactor"]),
            json!(["source"]),
        ] {
            assert!(
                !should_inject_code_actions(&json!({"params": {"context": {"only": only}}})),
                "must not inject for only={only}"
            );
        }

        let mut resp = json!({"jsonrpc": "2.0", "id": 2, "result": [{"title": "Organize imports"}]});
        assert!(inject_code_actions(&mut resp));
        assert_eq!(resp["result"].as_array().unwrap().len(), 6);

        let mut null_resp = json!({"jsonrpc": "2.0", "id": 3, "result": null});
        assert!(inject_code_actions(&mut null_resp));
        assert_eq!(null_resp["result"].as_array().unwrap().len(), 5);

        let mut err_resp = json!({"jsonrpc": "2.0", "id": 4, "error": {"code": -32603, "message": "err"}});
        assert!(!inject_code_actions(&mut err_resp));

        assert!(is_proxy_code_action_resolve(&json!({
            "method": "codeAction/resolve",
            "params": {"title": "Kotlin LSP: Reimport Project", "command": {"command": "kotlin-lsp-proxy.reimportProject"}}
        })));
        assert!(!is_proxy_code_action_resolve(&json!({
            "method": "codeAction/resolve",
            "params": {"title": "Organize imports", "command": {"command": "kotlin.organize.imports"}}
        })));
    }

    #[test]
    fn translates_import_log_and_build_output_notifications() {
        let import_log = json!({
            "jsonrpc": "2.0",
            "method": "intellij/importLog",
            "params": {"type": 2, "message": "Syncing Gradle"}
        });
        assert_eq!(
            translate_server_notification(&import_log),
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {"type": 2, "message": "[import] Syncing Gradle"}
            })))
        );

        let blank_import = json!({
            "jsonrpc": "2.0",
            "method": "intellij/importLog",
            "params": {"type": 3, "message": "   "}
        });
        assert_eq!(
            translate_server_notification(&blank_import),
            Some(NotificationTranslation::Suppress)
        );

        let build_err = json!({
            "jsonrpc": "2.0",
            "method": "intellij/buildOutput",
            "params": {"buildId": "b1", "line": "e: Unresolved reference", "category": "stderr"}
        });
        assert_eq!(
            translate_server_notification(&build_err),
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {"type": 1, "message": "[build] e: Unresolved reference"}
            })))
        );

        let build_ok = json!({
            "jsonrpc": "2.0",
            "method": "intellij/buildOutput",
            "params": {"buildId": "b1", "line": "BUILD SUCCESSFUL", "category": "stdout"}
        });
        assert_eq!(
            translate_server_notification(&build_ok),
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {"type": 3, "message": "[build] BUILD SUCCESSFUL"}
            })))
        );

        // Build warning + fallback from empty line to params.message
        let build_warn = json!({
            "jsonrpc": "2.0",
            "method": "intellij/buildOutput",
            "params": {"line": "", "message": "Deprecated flag", "category": "warning"}
        });
        assert_eq!(
            translate_server_notification(&build_warn),
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {"type": 2, "message": "[build] Deprecated flag"}
            })))
        );

        // Out-of-range importLog type clamps/defaults to Info (3)
        let bad_type = json!({
            "jsonrpc": "2.0",
            "method": "intellij/importLog",
            "params": {"type": 99, "message": "Hello"}
        });
        assert_eq!(
            translate_server_notification(&bad_type),
            Some(NotificationTranslation::Log(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {"type": 3, "message": "[import] Hello"}
            })))
        );

        assert_eq!(
            translate_server_notification(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {}
            })),
            None
        );
    }

    #[test]
    fn formats_server_status_report() {
        let summary = format_server_status(&json!({
            "pid": 4242,
            "uptimeMs": 65_000,
            "heapUsedBytes": 256 * 1024 * 1024,
            "heapMaxBytes": 2048 * 1024 * 1024u64,
            "rssBytes": 512 * 1024 * 1024,
            "threadCount": 40
        }));
        assert!(summary.contains("PID 4242"));
        assert!(summary.contains("65s"));
        assert!(summary.contains("256/2048 MiB"));
        assert!(summary.contains("512 MiB"));
        assert!(summary.contains("40 threads"));

        assert_eq!(format_server_status(&json!({})), "Kotlin LSP: running");
        let partial = format_server_status(&json!({"heapUsedBytes": 128 * 1024 * 1024}));
        assert_eq!(partial, "Kotlin LSP: heap 128 MiB");
    }

    #[test]
    fn command_runner_executes_all_five_commands_and_handles_unsupported_build_and_errors() {
        let root_dir = std::env::temp_dir().join(format!("kotlin-lsp-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root_dir);
        std::fs::create_dir_all(&root_dir).unwrap();
        let uri_map = UriMap::new(root_dir.join("kotlin-lsp-sources"));
        uri_map
            .register_decompiled(
                "jrt:///jdk!/java.base/java/lang/String.class",
                "class String",
                Some("java"),
            )
            .unwrap();

        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let stdin: SharedStdin =
            Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx: stdin_tx }))));
        let pending = Arc::new(PendingResponses::new());
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(VecWriter(Arc::clone(&out_buf))));
        let ws_root = Arc::new(Mutex::new(Some("/workspace/demo".to_string())));

        let runner = CommandRunner::new(
            Arc::clone(&stdin),
            Arc::clone(&pending),
            uri_map.clone(),
            output.clone(),
            Arc::clone(&ws_root),
        )
        .with_timeout(Duration::from_secs(2));

        // Mock server thread answering incoming requests on stdin_rx
        let pending_srv = Arc::clone(&pending);
        let srv = std::thread::spawn(move || {
            let mut acc = Vec::new();
            let mut handled = 0;
            while handled < 4 {
                let chunk = stdin_rx.recv_timeout(Duration::from_secs(3)).unwrap();
                acc.extend_from_slice(&chunk);
                let msgs = read_all_messages(&acc);
                if msgs.len() > handled {
                    for msg in &msgs[handled..] {
                        let id = msg["id"].as_str().unwrap().to_string();
                        let method = msg["method"].as_str().unwrap();
                        let reply = match method {
                            "intellij/reloadWorkspace" => {
                                json!({"jsonrpc": "2.0", "id": id, "result": null})
                            }
                            "intellij/serverStatus" => {
                                json!({"jsonrpc": "2.0", "id": id, "result": {"pid": 7, "uptimeMs": 5000}})
                            }
                            "workspace/executeCommand" => {
                                match msg["params"]["command"].as_str().unwrap() {
                                    "intellij.build" => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {"reason": "No build tool", "unsupported": ["No build tool"]}
                                    }),
                                    "exportWorkspace" => {
                                        assert_eq!(
                                            msg["params"]["arguments"],
                                            json!(["/workspace/demo"])
                                        );
                                        json!({"jsonrpc": "2.0", "id": id, "result": null})
                                    }
                                    other => panic!("unexpected command {other}"),
                                }
                            }
                            other => panic!("unexpected method {other}"),
                        };
                        pending_srv.complete(&id, reply);
                        handled += 1;
                    }
                }
            }
        });

        runner.execute(json!(101), ProxyCommand::ReimportProject);
        runner.execute(json!(102), ProxyCommand::BuildProject);
        runner.execute(json!(103), ProxyCommand::ExportWorkspace);
        runner.execute(json!(104), ProxyCommand::ClearSourceCache);
        runner.execute(json!(105), ProxyCommand::ServerStatus);

        srv.join().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let msgs = read_all_messages(&out_buf.lock().unwrap());
            let ids: Vec<i64> = msgs
                .iter()
                .filter_map(|m| m.get("id").and_then(Value::as_i64))
                .collect();
            if ids.len() >= 5 || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // ExportWorkspace without workspace_root -> JSON-RPC error
        *ws_root.lock().unwrap() = None;
        runner.execute(json!(106), ProxyCommand::ExportWorkspace);

        runner.shutdown();
        output.shutdown();

        let msgs = read_all_messages(&out_buf.lock().unwrap());
        for ok_id in [101, 102, 103, 104, 105] {
            let r = msgs
                .iter()
                .find(|m| m.get("id") == Some(&json!(ok_id)))
                .unwrap();
            assert!(r.get("error").is_none(), "expected ok for id {ok_id}: {r}");
        }
        let err_106 = msgs
            .iter()
            .find(|m| m.get("id") == Some(&json!(106)))
            .unwrap();
        assert!(err_106.get("error").is_some());

        // Unsupported build should emit a Warning (type 2) showMessage
        assert!(msgs.iter().any(|m| {
            m.get("method").and_then(Value::as_str) == Some("window/showMessage")
                && m.pointer("/params/type").and_then(Value::as_i64) == Some(2)
                && m.pointer("/params/message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .contains("No build tool")
        }));

        let _ = std::fs::remove_dir_all(&root_dir);
    }

    #[test]
    fn command_runner_cancels_inflight_command_and_forwards_cancel_request() {
        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let stdin: SharedStdin =
            Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx: stdin_tx }))));
        let pending = Arc::new(PendingResponses::new());
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(VecWriter(Arc::clone(&out_buf))));
        let ws_root = Arc::new(Mutex::new(None));
        let uri_map = UriMap::new(std::env::temp_dir().join("kotlin-lsp-cmd-cancel"));

        let runner = CommandRunner::new(
            Arc::clone(&stdin),
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            ws_root,
        )
        .with_timeout(Duration::from_secs(5));

        runner.execute(json!(201), ProxyCommand::ReimportProject);

        let first_chunk = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let reqs = read_all_messages(&first_chunk);
        let server_proxy_id = reqs[0]["id"].as_str().unwrap().to_string();

        assert!(runner.cancel_request(&json!(201)));
        assert!(!runner.cancel_request(&json!(201)));

        let cancel_chunk = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let cancels = read_all_messages(&cancel_chunk);
        assert_eq!(cancels[0]["method"], "$/cancelRequest");
        assert_eq!(cancels[0]["params"]["id"], server_proxy_id);

        pending.complete(
            &server_proxy_id,
            json!({"jsonrpc": "2.0", "id": server_proxy_id, "result": null}),
        );
        runner.shutdown();
        output.shutdown();

        let msgs = read_all_messages(&out_buf.lock().unwrap());
        let replies: Vec<&Value> = msgs
            .iter()
            .filter(|m| m.get("id") == Some(&json!(201)))
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["error"]["code"], -32800);
    }

    #[test]
    fn command_runner_handles_build_success_server_error_and_timeout_with_cancel() {
        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let stdin: SharedStdin =
            Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx: stdin_tx }))));
        let pending = Arc::new(PendingResponses::new());
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(VecWriter(Arc::clone(&out_buf))));
        let ws_root = Arc::new(Mutex::new(Some("/workspace/demo".to_string())));
        let uri_map = UriMap::new(std::env::temp_dir().join("kotlin-lsp-cmd-err"));

        let runner = CommandRunner::new(
            Arc::clone(&stdin),
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            ws_root,
        )
        .with_timeout(Duration::from_millis(80));

        // 1. Successful buildProject
        runner.execute(json!(301), ProxyCommand::BuildProject);
        let chunk1 = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let id1 = read_all_messages(&chunk1)[0]["id"].as_str().unwrap().to_string();
        pending.complete(&id1, json!({"jsonrpc": "2.0", "id": id1, "result": {}}));

        // 2. Server JSON-RPC error on reimportProject
        runner.execute(json!(302), ProxyCommand::ReimportProject);
        let chunk2 = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let id2 = read_all_messages(&chunk2)[0]["id"].as_str().unwrap().to_string();
        pending.complete(
            &id2,
            json!({"jsonrpc": "2.0", "id": id2, "error": {"code": -32000, "message": "Gradle broken"}}),
        );

        // 3. Timeout on serverStatus -> forwards $/cancelRequest and returns timeout error
        runner.execute(json!(303), ProxyCommand::ServerStatus);
        let chunk3 = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let id3 = read_all_messages(&chunk3)[0]["id"].as_str().unwrap().to_string();
        let cancel_chunk = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let cancel_msgs = read_all_messages(&cancel_chunk);
        assert_eq!(cancel_msgs[0]["method"], "$/cancelRequest");
        assert_eq!(cancel_msgs[0]["params"]["id"], id3);

        runner.shutdown();
        output.shutdown();

        let msgs = read_all_messages(&out_buf.lock().unwrap());
        let r301 = msgs.iter().find(|m| m.get("id") == Some(&json!(301))).unwrap();
        assert!(r301.get("error").is_none());
        assert!(msgs.iter().any(|m| {
            m.get("method").and_then(Value::as_str) == Some("window/showMessage")
                && m.pointer("/params/message").and_then(Value::as_str) == Some("Kotlin LSP: build finished")
        }));

        let r302 = msgs.iter().find(|m| m.get("id") == Some(&json!(302))).unwrap();
        assert_eq!(r302["error"]["code"], -32000);
        assert!(r302["error"]["message"].as_str().unwrap().contains("Gradle broken"));

        let r303 = msgs.iter().find(|m| m.get("id") == Some(&json!(303))).unwrap();
        assert!(r303["error"]["message"].as_str().unwrap().contains("timed out"));
    }

    #[test]
    fn reimport_command_preserves_monorepo_discovered_projects() {
        let dir = std::env::temp_dir().join(format!("kotlin-cmd-mono-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = dir.join("svc-a");
        std::fs::create_dir_all(svc.join("src")).unwrap();
        std::fs::write(svc.join("settings.gradle.kts"), "").unwrap();
        std::fs::write(svc.join("src/App.kt"), "fun main() {}").unwrap();

        let (stdin_tx, stdin_rx) = mpsc::channel::<Vec<u8>>();
        let shared_stdin: SharedStdin =
            Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx: stdin_tx }))));
        let pending = Arc::new(PendingResponses::new());
        let output = Output::start_with_writer(Box::new(io::sink()));

        let monorepo = MonorepoManager::with_timings(
            Arc::clone(&shared_stdin),
            Arc::clone(&pending),
            output.clone(),
            Duration::from_secs(60),
            Duration::from_secs(5),
        );
        monorepo.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": crate::uri_map::path_to_file_uri(&dir), "name": "mono"}]
        }));

        let runner = CommandRunner::new(
            Arc::clone(&shared_stdin),
            Arc::clone(&pending),
            UriMap::new(dir.join("cache")),
            output.clone(),
            Arc::new(Mutex::new(None)),
        )
        .with_monorepo(monorepo.clone());

        // Active monorepo with 0 discovered projects -> sends {}
        runner.execute(json!(400), ProxyCommand::ReimportProject);
        let empty_chunk = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let empty_sent = read_all_messages(&empty_chunk);
        assert_eq!(empty_sent[0]["method"], "intellij/reloadWorkspace");
        assert_eq!(empty_sent[0]["params"], json!({}));
        let id0 = empty_sent[0]["id"].as_str().unwrap().to_string();
        pending.complete(&id0, json!({"jsonrpc": "2.0", "id": id0, "result": null}));

        // After discovering svc-a -> preserves initializationOptions.projects
        assert!(monorepo.note_opened_uri(&crate::uri_map::path_to_file_uri(&svc.join("src/App.kt"))));

        runner.execute(json!(401), ProxyCommand::ReimportProject);
        let chunk = stdin_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let sent = read_all_messages(&chunk);
        assert_eq!(sent[0]["method"], "intellij/reloadWorkspace");
        let projects = sent[0]["params"]["initializationOptions"]["projects"]
            .as_array()
            .unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["type"], "gradle");
        let id = sent[0]["id"].as_str().unwrap().to_string();
        pending.complete(&id, json!({"jsonrpc": "2.0", "id": id, "result": null}));

        runner.shutdown();
        monorepo.shutdown();
        output.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

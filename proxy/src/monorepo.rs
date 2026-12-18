//! Lazy monorepo subproject discovery and debounced `intellij/reloadWorkspace` manager.
//!
//! When Zed opens a monorepo root that has no build system directly at its root (and the user has
//! not configured explicit `initializationOptions.projects` or `.vscode/settings.json`
//! `intellij.projects`), `kotlin-lsp` skips importing the workspace. `MonorepoManager` watches
//! opened file URIs, walks upward strictly below the workspace root to locate the enclosing
//! Gradle or Maven subproject, batches bursts via a short debounce, and triggers
//! `intellij/reloadWorkspace` with the accumulated `projects` list.

#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    decompile::SharedStdin,
    lsp::encode_lsp,
    output::Output,
    pending::PendingResponses,
    uri_map::{canonicalize_best_effort, file_uri_to_path, path_to_file_uri},
};

pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(150);
pub const DEFAULT_RELOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_VSCODE_SETTINGS_BYTES: u64 = 256 * 1024;

/// Build markers whose exact filename (case-sensitive on case-insensitive filesystems) indicates
/// a supported project directly at a workspace root.
const CASE_SENSITIVE_ROOT_BUILD_FILES: &[&str] = &["BUILD", "WORKSPACE"];

const ROOT_BUILD_FILES: &[&str] = &[
    "settings.gradle.kts",
    "settings.gradle",
    "build.gradle.kts",
    "build.gradle",
    "pom.xml",
    "MODULE.bazel",
    "WORKSPACE.bazel",
    "BUILD.bazel",
    "project.yaml",
    "module.yaml",
    "workspace.json",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredProject {
    pub project_type: &'static str,
    pub root: PathBuf,
    pub uri: String,
    dedup_key: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    pub lexical: PathBuf,
    pub canonical: PathBuf,
}

impl WorkspaceRoot {
    pub fn from_path(path: PathBuf) -> Self {
        let canonical = canonicalize_best_effort(&path);
        Self {
            lexical: path,
            canonical,
        }
    }
}

struct MonorepoState {
    active: bool,
    workspace_roots: Vec<WorkspaceRoot>,
    base_init_options: Map<String, Value>,
    discovered: Vec<DiscoveredProject>,
    generation: u64,
    last_change: Option<Instant>,
    shutdown: bool,
    worker_started: bool,
    worker_handle: Option<thread::JoinHandle<()>>,
    in_flight_proxy_id: Option<String>,
}

struct MonorepoInner {
    active_flag: AtomicBool,
    state: Mutex<MonorepoState>,
    cvar: Condvar,
    stdin: SharedStdin,
    pending: Arc<PendingResponses>,
    output: Output,
    debounce: Duration,
    reload_timeout: Duration,
}

#[derive(Clone)]
pub struct MonorepoManager {
    inner: Arc<MonorepoInner>,
}

impl MonorepoManager {
    pub fn new(stdin: SharedStdin, pending: Arc<PendingResponses>, output: Output) -> Self {
        Self::with_timings(stdin, pending, output, DEFAULT_DEBOUNCE, DEFAULT_RELOAD_TIMEOUT)
    }

    pub fn with_timings(
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        output: Output,
        debounce: Duration,
        reload_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(MonorepoInner {
                active_flag: AtomicBool::new(false),
                state: Mutex::new(MonorepoState {
                    active: false,
                    workspace_roots: Vec::new(),
                    base_init_options: Map::new(),
                    discovered: Vec::new(),
                    generation: 0,
                    last_change: None,
                    shutdown: false,
                    worker_started: false,
                    worker_handle: None,
                    in_flight_proxy_id: None,
                }),
                cvar: Condvar::new(),
                stdin,
                pending,
                output,
                debounce,
                reload_timeout,
            }),
        }
    }

    pub fn configure_from_initialize(&self, params: &Value) {
        let workspace_roots = extract_workspace_roots(params);
        let base_init_options = params
            .get("initializationOptions")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let has_explicit_projects = base_init_options
            .get("projects")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let any_root_has_build = workspace_roots
            .iter()
            .any(|r| has_root_build_system(&r.canonical));

        let active = !workspace_roots.is_empty() && !has_explicit_projects && !any_root_has_build;

        let mut st = self.inner.state.lock().unwrap();
        st.workspace_roots = workspace_roots;
        st.base_init_options = base_init_options;
        st.active = active;
        self.inner.active_flag.store(active, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.inner.active_flag.load(Ordering::Acquire)
    }

    pub fn note_opened_uri(&self, uri: &str) -> bool {
        if !self.is_active() {
            return false;
        }
        let Some(file_path) = file_uri_to_path(uri) else {
            return false;
        };

        let workspace_roots = {
            let st = self.inner.state.lock().unwrap();
            if !st.active || st.shutdown {
                return false;
            }
            st.workspace_roots.clone()
        };

        let Some(project) = find_enclosing_subproject(&file_path, &workspace_roots) else {
            return false;
        };

        let mut st = self.inner.state.lock().unwrap();
        if !st.active || st.shutdown {
            return false;
        }
        if st
            .discovered
            .iter()
            .any(|p| paths_equal(&p.dedup_key, &project.dedup_key))
        {
            return false;
        }

        // Spawn worker while holding `st` so `shutdown()` can never miss the handle, and if
        // spawning fails, leave state untouched so a later `didOpen` can retry.
        if !st.worker_started {
            let inner = Arc::clone(&self.inner);
            match thread::Builder::new()
                .name("kotlin-lsp-monorepo".to_string())
                .spawn(move || run_reload_worker(inner))
            {
                Ok(handle) => {
                    st.worker_started = true;
                    st.worker_handle = Some(handle);
                }
                Err(err) => {
                    lsp_error!("Failed to spawn monorepo reload worker: {err}");
                    return false;
                }
            }
        }

        st.discovered.push(project);
        st.generation += 1;
        st.last_change = Some(Instant::now());
        self.inner.cvar.notify_all();
        true
    }

    pub fn reload_params(&self) -> Option<Value> {
        if !self.is_active() {
            return None;
        }
        let st = self.inner.state.lock().unwrap();
        if !st.active || st.discovered.is_empty() {
            return None;
        }
        Some(build_reload_params(&st.base_init_options, &st.discovered))
    }

    pub fn maybe_downgrade_show_message(&self, msg: &Value) -> Option<Value> {
        if !self.is_active() {
            return None;
        }
        if msg.get("id").is_some()
            || msg.get("method").and_then(Value::as_str) != Some("window/showMessage")
        {
            return None;
        }
        let text = msg.pointer("/params/message").and_then(Value::as_str)?;
        if text.starts_with("Project import skipped for ")
            && text.contains("no supported build system found in the project root")
        {
            return Some(json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {
                    "type": 3,
                    "message": format!(
                        "[monorepo] {text} (nested Gradle/Maven projects will be imported automatically as you open files)"
                    )
                }
            }));
        }
        None
    }

    pub fn shutdown(&self) {
        let (in_flight, handle) = {
            let mut st = self.inner.state.lock().unwrap();
            st.shutdown = true;
            self.inner.cvar.notify_all();
            (st.in_flight_proxy_id.take(), st.worker_handle.take())
        };
        if let Some(proxy_id) = in_flight {
            self.inner.pending.remove(&proxy_id);
        }
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn run_reload_worker(inner: Arc<MonorepoInner>) {
    let mut applied_generation = 0u64;

    loop {
        let snapshot = {
            let mut st = inner.state.lock().unwrap();
            loop {
                if st.shutdown {
                    return;
                }
                if st.generation != applied_generation && !st.discovered.is_empty() {
                    let elapsed = st
                        .last_change
                        .map(|t| t.elapsed())
                        .unwrap_or(inner.debounce);
                    if elapsed >= inner.debounce {
                        let params = build_reload_params(&st.base_init_options, &st.discovered);
                        let summary = st
                            .discovered
                            .iter()
                            .map(|p| format!("{}:{}", p.project_type, p.root.display()))
                            .collect::<Vec<_>>()
                            .join(", ");
                        break (st.generation, params, summary);
                    }
                    let wait_for = inner.debounce - elapsed;
                    let (guard, _) = inner.cvar.wait_timeout(st, wait_for).unwrap();
                    st = guard;
                } else {
                    st = inner.cvar.wait(st).unwrap();
                }
            }
        };

        let (target_generation, params, summary) = snapshot;

        let (proxy_id, rx) = inner.pending.register();
        {
            let mut st = inner.state.lock().unwrap();
            if st.shutdown {
                drop(st);
                inner.pending.remove(&proxy_id);
                return;
            }
            st.in_flight_proxy_id = Some(proxy_id.clone());
        }

        let req = encode_lsp(&json!({
            "jsonrpc": "2.0",
            "id": proxy_id,
            "method": "intellij/reloadWorkspace",
            "params": params
        }));

        if let Err(err) = crate::write_shared_stdin(&inner.stdin, req.as_bytes()) {
            inner.pending.remove(&proxy_id);
            inner.state.lock().unwrap().in_flight_proxy_id = None;
            inner.output.send_value(&json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {
                    "type": 1,
                    "message": format!("kotlin-lsp-proxy: failed to send monorepo reload: {err}")
                }
            }));
            return;
        }

        inner.output.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage",
            "params": {
                "type": 3,
                "message": format!("kotlin-lsp-proxy: importing discovered subproject(s): {summary}")
            }
        }));

        match rx.recv_timeout(inner.reload_timeout) {
            Ok(resp) => {
                if let Some(err) = resp.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("workspace reload failed");
                    inner.output.send_value(&json!({
                        "jsonrpc": "2.0",
                        "method": "window/logMessage",
                        "params": {
                            "type": 2,
                            "message": format!("kotlin-lsp-proxy: monorepo reload returned error: {msg}")
                        }
                    }));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                inner.pending.remove(&proxy_id);
                let cancel = encode_lsp(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancelRequest",
                    "params": {"id": proxy_id}
                }));
                let _ = crate::write_shared_stdin(&inner.stdin, cancel.as_bytes());
                inner.output.send_value(&json!({
                    "jsonrpc": "2.0",
                    "method": "window/logMessage",
                    "params": {
                        "type": 2,
                        "message": "kotlin-lsp-proxy: monorepo workspace reload timed out"
                    }
                }));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                inner.pending.remove(&proxy_id);
                inner.state.lock().unwrap().in_flight_proxy_id = None;
                return;
            }
        }

        inner.state.lock().unwrap().in_flight_proxy_id = None;
        applied_generation = target_generation;
    }
}

fn build_reload_params(base_init_options: &Map<String, Value>, projects: &[DiscoveredProject]) -> Value {
    let mut init_opts = base_init_options.clone();
    let arr: Vec<Value> = projects
        .iter()
        .map(|p| {
            json!({
                "type": p.project_type,
                "path": p.uri
            })
        })
        .collect();
    init_opts.insert("projects".to_string(), Value::Array(arr));
    json!({
        "initializationOptions": Value::Object(init_opts)
    })
}

fn extract_workspace_roots(params: &Value) -> Vec<WorkspaceRoot> {
    let mut roots = Vec::new();
    if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array) {
        for folder in folders {
            if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                if let Some(path) = file_uri_to_path(uri) {
                    push_unique_root(&mut roots, WorkspaceRoot::from_path(path));
                }
            }
        }
    }
    if roots.is_empty() {
        if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
            if let Some(path) = file_uri_to_path(root_uri) {
                push_unique_root(&mut roots, WorkspaceRoot::from_path(path));
            }
        }
    }
    if roots.is_empty() {
        if let Some(root_path) = params
            .get("rootPath")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            push_unique_root(&mut roots, WorkspaceRoot::from_path(PathBuf::from(root_path)));
        }
    }
    roots
}

fn push_unique_root(roots: &mut Vec<WorkspaceRoot>, candidate: WorkspaceRoot) {
    if !roots
        .iter()
        .any(|existing| paths_equal(&existing.canonical, &candidate.canonical))
    {
        roots.push(candidate);
    }
}

fn normalize_cmp_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    normalize_cmp_path(a) == normalize_cmp_path(b)
}

fn path_starts_with(path: &Path, base: &Path) -> bool {
    normalize_cmp_path(path).starts_with(normalize_cmp_path(base))
}

fn strip_jsonc_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if in_string {
            let ch = input[i..].chars().next().unwrap();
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
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            in_line_comment = true;
            i += 2;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            in_block_comment = true;
            i += 2;
        } else {
            let ch = input[i..].chars().next().unwrap();
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn has_vscode_intellij_projects(root: &Path) -> bool {
    let settings_path = root.join(".vscode").join("settings.json");
    let Ok(meta) = fs::metadata(&settings_path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_VSCODE_SETTINGS_BYTES {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&settings_path) else {
        return false;
    };
    let clean = strip_jsonc_comments(&raw);
    let Ok(val) = serde_json::from_str::<Value>(&clean) else {
        return false;
    };
    val.get("intellij.projects")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
        || val
            .pointer("/intellij/projects")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
}

pub fn has_root_build_system(root: &Path) -> bool {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let matched = CASE_SENSITIVE_ROOT_BUILD_FILES.contains(&name_str)
                || ROOT_BUILD_FILES
                    .iter()
                    .any(|f| name_str.eq_ignore_ascii_case(f));
            if matched && entry.path().is_file() {
                return true;
            }
        }
    }
    root.join(".idea").join("modules.xml").is_file() || has_vscode_intellij_projects(root)
}

fn has_gradle_settings(dir: &Path) -> bool {
    dir.join("settings.gradle.kts").is_file() || dir.join("settings.gradle").is_file()
}

fn has_gradle_build(dir: &Path) -> bool {
    dir.join("build.gradle.kts").is_file() || dir.join("build.gradle").is_file()
}

fn has_maven_pom(dir: &Path) -> bool {
    dir.join("pom.xml").is_file()
}

fn match_workspace_root<'a>(
    file_path: &Path,
    workspace_roots: &'a [WorkspaceRoot],
) -> Option<(PathBuf, &'a Path)> {
    // Try lexical match first so symlinked subprojects inside the monorepo remain within the
    // workspace root instead of canonicalizing outside it.
    if let Some(ws) = workspace_roots
        .iter()
        .filter(|r| path_starts_with(file_path, &r.lexical) && !paths_equal(file_path, &r.lexical))
        .max_by_key(|r| r.lexical.components().count())
    {
        return Some((file_path.to_path_buf(), ws.lexical.as_path()));
    }

    // Fall back to canonical match (e.g. macOS `/var` vs `/private/var` workspace root symlinks).
    let canon_file = canonicalize_best_effort(file_path);
    let ws = workspace_roots
        .iter()
        .filter(|r| {
            path_starts_with(&canon_file, &r.canonical) && !paths_equal(&canon_file, &r.canonical)
        })
        .max_by_key(|r| r.canonical.components().count())?;
    Some((canon_file, ws.canonical.as_path()))
}

pub fn find_enclosing_subproject(
    file_path: &Path,
    workspace_roots: &[WorkspaceRoot],
) -> Option<DiscoveredProject> {
    let (matched_path, ws_root) = match_workspace_root(file_path, workspace_roots)?;

    // Collect ancestors strictly below `ws_root` in inner-to-outer order. If a directory path
    // itself is passed, include it so directory URIs do not skip themselves.
    let mut ancestors = Vec::new();
    let mut cur = if matched_path.is_dir() {
        Some(matched_path.as_path())
    } else {
        matched_path.parent()
    };
    while let Some(dir) = cur {
        if !path_starts_with(dir, ws_root) || paths_equal(dir, ws_root) {
            break;
        }
        ancestors.push(dir.to_path_buf());
        cur = dir.parent();
    }

    if ancestors.is_empty() {
        return None;
    }

    // Find the innermost directory containing a Gradle or Maven marker.
    let mut first_idx = None;
    let mut owning_family: Option<&'static str> = None;
    for (idx, dir) in ancestors.iter().enumerate() {
        if has_gradle_settings(dir) || has_gradle_build(dir) {
            first_idx = Some(idx);
            owning_family = Some("gradle");
            break;
        }
        if has_maven_pom(dir) {
            first_idx = Some(idx);
            owning_family = Some("maven");
            break;
        }
    }

    let start = first_idx?;
    let mut family = owning_family?;

    // Walk outward from the innermost marker, stopping if an intervening directory belongs
    // exclusively to a different build system so we never jump across mixed build boundaries.
    let mut chosen_root: Option<PathBuf> = None;
    let mut outermost_gradle_settings: Option<PathBuf> = None;
    let mut outermost_gradle_build: Option<PathBuf> = None;

    for dir in &ancestors[start..] {
        let g_settings = has_gradle_settings(dir);
        let g_build = has_gradle_build(dir);
        let g_any = g_settings || g_build;
        let m_pom = has_maven_pom(dir);

        match family {
            "gradle" => {
                if m_pom && !g_any {
                    break;
                }
                if g_settings {
                    outermost_gradle_settings = Some(dir.clone());
                } else if g_build {
                    outermost_gradle_build = Some(dir.clone());
                }
            }
            "maven" => {
                if g_any && !m_pom {
                    break;
                }
                if m_pom {
                    chosen_root = Some(dir.clone());
                }
            }
            _ => return None,
        }
    }

    let final_root = match family {
        "gradle" => outermost_gradle_settings.or(outermost_gradle_build)?,
        "maven" => {
            let root = chosen_root?;
            // Enforce same-root priority: Gradle (`settings.gradle(.kts)` / `build.gradle(.kts)`)
            // wins over Maven (`pom.xml`) when both exist in the resolved root directory.
            if has_gradle_settings(&root) || has_gradle_build(&root) {
                family = "gradle";
            }
            root
        }
        _ => return None,
    };

    let dedup_key = normalize_cmp_path(&canonicalize_best_effort(&final_root));
    Some(DiscoveredProject {
        project_type: family,
        uri: path_to_file_uri(&final_root),
        root: final_root,
        dedup_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::{parse_lsp_content, LspReader};
    use std::{
        fs,
        io::{self, Cursor, Write},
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

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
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

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kotlin-monorepo-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_all_root_build_systems_vscode_projects_and_fallbacks() {
        let base = make_temp_dir("root-detect");
        let (tx, _rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let output = Output::start_with_writer(Box::new(io::sink()));

        // Empty root + empty explicit `projects: []` -> monorepo mode active
        let empty = base.join("empty");
        fs::create_dir_all(&empty).unwrap();
        // Lowercase "build" or "workspace" files must NOT falsely trigger Bazel BUILD/WORKSPACE
        fs::write(empty.join("build"), "script").unwrap();
        fs::write(empty.join("workspace"), "notes").unwrap();
        assert!(!has_root_build_system(&empty));

        let mgr = MonorepoManager::new(Arc::clone(&stdin), Arc::clone(&pending), output.clone());
        mgr.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&empty), "name": "mono"}],
            "initializationOptions": {"projects": []}
        }));
        assert!(mgr.is_active());

        // rootUri and rootPath fallbacks
        let mgr_root_uri =
            MonorepoManager::new(Arc::clone(&stdin), Arc::clone(&pending), output.clone());
        mgr_root_uri.configure_from_initialize(&json!({
            "rootUri": path_to_file_uri(&empty)
        }));
        assert!(mgr_root_uri.is_active());

        let mgr_root_path =
            MonorepoManager::new(Arc::clone(&stdin), Arc::clone(&pending), output.clone());
        mgr_root_path.configure_from_initialize(&json!({
            "rootPath": empty.to_string_lossy()
        }));
        assert!(mgr_root_path.is_active());

        // Explicit non-empty initializationOptions.projects -> disabled
        let mgr_explicit =
            MonorepoManager::new(Arc::clone(&stdin), Arc::clone(&pending), output.clone());
        mgr_explicit.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&empty), "name": "mono"}],
            "initializationOptions": {
                "projects": [{"type": "gradle", "path": path_to_file_uri(&empty.join("svc"))}]
            }
        }));
        assert!(!mgr_explicit.is_active());

        // All supported root markers disable monorepo mode
        for (idx, marker) in [
            "settings.gradle.kts",
            "build.gradle.kts",
            "pom.xml",
            "MODULE.bazel",
            "WORKSPACE",
            "BUILD",
            "project.yaml",
            "module.yaml",
            "workspace.json",
        ]
        .iter()
        .enumerate()
        {
            let d = base.join(format!("m{idx}"));
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(marker), "").unwrap();
            assert!(has_root_build_system(&d), "expected root marker {marker}");
        }

        // .idea/modules.xml
        let idea_dir = base.join("idea-proj");
        fs::create_dir_all(idea_dir.join(".idea")).unwrap();
        fs::write(idea_dir.join(".idea/modules.xml"), "<project/>").unwrap();
        assert!(has_root_build_system(&idea_dir));

        // .vscode/settings.json with JSONC comments and intellij.projects
        let vscode_dir = base.join("vscode-proj");
        fs::create_dir_all(vscode_dir.join(".vscode")).unwrap();
        fs::write(
            vscode_dir.join(".vscode/settings.json"),
            "// comment\n{\n  \"intellij.projects\": [{\"type\": \"gradle\", \"path\": \"file:///x\"}]\n}\n",
        )
        .unwrap();
        assert!(has_root_build_system(&vscode_dir));

        let mgr_vscode = MonorepoManager::new(stdin, pending, output.clone());
        mgr_vscode.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&vscode_dir), "name": "v"}]
        }));
        assert!(!mgr_vscode.is_active());

        output.shutdown();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolves_gradle_maven_mixed_boundaries_dual_root_symlinks_and_multi_workspace_roots() {
        let mono = make_temp_dir("resolve");
        let ws = WorkspaceRoot::from_path(mono.clone());

        // 1. Multi-module Gradle: mono/svc-a/settings.gradle.kts + mono/svc-a/api/build.gradle.kts
        let svc_a = mono.join("svc-a");
        let svc_a_file = svc_a.join("api/src/main/kotlin/Main.kt");
        fs::create_dir_all(svc_a_file.parent().unwrap()).unwrap();
        fs::write(svc_a.join("settings.gradle.kts"), "").unwrap();
        fs::write(svc_a.join("api/build.gradle.kts"), "").unwrap();
        fs::write(&svc_a_file, "fun main() {}").unwrap();

        let p_a = find_enclosing_subproject(&svc_a_file, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_a.project_type, "gradle");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_a.root),
            &canonicalize_best_effort(&svc_a)
        ));

        // Directory URI itself resolves to svc-a without skipping itself
        let p_dir = find_enclosing_subproject(&svc_a, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_dir.project_type, "gradle");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_dir.root),
            &canonicalize_best_effort(&svc_a)
        ));

        // 2. Standalone Gradle with space in directory name
        let svc_b = mono.join("my svc");
        let svc_b_file = svc_b.join("src/App.kt");
        fs::create_dir_all(svc_b_file.parent().unwrap()).unwrap();
        fs::write(svc_b.join("build.gradle.kts"), "").unwrap();
        fs::write(&svc_b_file, "fun main() {}").unwrap();

        let p_b = find_enclosing_subproject(&svc_b_file, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_b.project_type, "gradle");
        assert!(p_b.uri.contains("my%20svc"));

        // 3. Multi-module Maven: mono/mvn-a/pom.xml + mono/mvn-a/core/pom.xml
        let mvn_a = mono.join("mvn-a");
        let mvn_file = mvn_a.join("core/src/main/kotlin/Core.kt");
        fs::create_dir_all(mvn_file.parent().unwrap()).unwrap();
        fs::write(mvn_a.join("pom.xml"), "<project/>").unwrap();
        fs::write(mvn_a.join("core/pom.xml"), "<project/>").unwrap();
        fs::write(&mvn_file, "class Core").unwrap();

        let p_mvn = find_enclosing_subproject(&mvn_file, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_mvn.project_type, "maven");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_mvn.root),
            &canonicalize_best_effort(&mvn_a)
        ));

        // 4. Nested mixed boundary: outer/pom.xml -> gradle-sub/settings.gradle.kts -> inner-mvn/pom.xml
        // Must NOT jump past gradle-sub to outer!
        let outer1 = mono.join("outer-mvn");
        let g_mid = outer1.join("gradle-sub");
        let m_inner = g_mid.join("inner-mvn");
        let m_inner_file = m_inner.join("src/App.kt");
        fs::create_dir_all(m_inner_file.parent().unwrap()).unwrap();
        fs::write(outer1.join("pom.xml"), "<project/>").unwrap();
        fs::write(g_mid.join("settings.gradle.kts"), "").unwrap();
        fs::write(m_inner.join("pom.xml"), "<project/>").unwrap();
        fs::write(&m_inner_file, "class App").unwrap();

        let p_m_inner =
            find_enclosing_subproject(&m_inner_file, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_m_inner.project_type, "maven");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_m_inner.root),
            &canonicalize_best_effort(&m_inner)
        ));

        // 5. Symmetric mixed boundary: outer-g/settings.gradle.kts -> mvn-mid/pom.xml -> g-leaf/build.gradle.kts
        let outer2 = mono.join("outer-gradle");
        let m_mid = outer2.join("mvn-mid");
        let g_leaf = m_mid.join("gradle-leaf");
        let g_leaf_file = g_leaf.join("src/Leaf.kt");
        fs::create_dir_all(g_leaf_file.parent().unwrap()).unwrap();
        fs::write(outer2.join("settings.gradle.kts"), "").unwrap();
        fs::write(m_mid.join("pom.xml"), "<project/>").unwrap();
        fs::write(g_leaf.join("build.gradle.kts"), "").unwrap();
        fs::write(&g_leaf_file, "class Leaf").unwrap();

        let p_g_leaf = find_enclosing_subproject(&g_leaf_file, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_g_leaf.project_type, "gradle");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_g_leaf.root),
            &canonicalize_best_effort(&g_leaf)
        ));

        // 6. Dual-marker root: dual/settings.gradle.kts + dual/pom.xml + dual/sub/pom.xml -> Gradle wins
        let dual = mono.join("dual");
        let dual_file = dual.join("sub/src/Dual.kt");
        fs::create_dir_all(dual_file.parent().unwrap()).unwrap();
        fs::write(dual.join("settings.gradle.kts"), "").unwrap();
        fs::write(dual.join("pom.xml"), "<project/>").unwrap();
        fs::write(dual.join("sub/pom.xml"), "<project/>").unwrap();
        fs::write(&dual_file, "class Dual").unwrap();

        let p_dual = find_enclosing_subproject(&dual_file, std::slice::from_ref(&ws)).unwrap();
        assert_eq!(p_dual.project_type, "gradle");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_dual.root),
            &canonicalize_best_effort(&dual)
        ));

        // 7. Multi-root longest-prefix workspace selection
        let nested_ws = WorkspaceRoot::from_path(mono.join("outer-mvn"));
        let p_multi = find_enclosing_subproject(&m_inner_file, &[ws.clone(), nested_ws]).unwrap();
        assert_eq!(p_multi.project_type, "maven");
        assert!(paths_equal(
            &canonicalize_best_effort(&p_multi.root),
            &canonicalize_best_effort(&m_inner)
        ));

        // 8. Symlinked subproject pointing outside monorepo still resolves when opened via monorepo path
        #[cfg(unix)]
        {
            let ext_target = make_temp_dir("symlink-target");
            fs::create_dir_all(ext_target.join("src")).unwrap();
            fs::write(ext_target.join("settings.gradle.kts"), "").unwrap();
            fs::write(ext_target.join("src/Linked.kt"), "fun main() {}").unwrap();
            let link_path = mono.join("linked-svc");
            std::os::unix::fs::symlink(&ext_target, &link_path).unwrap();

            let p_link = find_enclosing_subproject(
                &link_path.join("src/Linked.kt"),
                std::slice::from_ref(&ws),
            )
            .unwrap();
            assert_eq!(p_link.project_type, "gradle");
            assert_eq!(p_link.root, link_path);
            let _ = fs::remove_dir_all(&ext_target);
        }

        // 9. File directly at monorepo root or outside monorepo -> None
        let root_file = mono.join("Loose.kt");
        fs::write(&root_file, "fun main() {}").unwrap();
        assert!(find_enclosing_subproject(&root_file, std::slice::from_ref(&ws)).is_none());
        assert!(find_enclosing_subproject(
            Path::new("/completely/outside/Main.kt"),
            std::slice::from_ref(&ws)
        )
        .is_none());

        let _ = fs::remove_dir_all(&mono);
    }

    #[test]
    fn downgrades_project_import_skipped_only_when_active() {
        let dir = make_temp_dir("downgrade");
        let (tx, _rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let output = Output::start_with_writer(Box::new(io::sink()));

        let skipped = json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": {
                "type": 3,
                "message": "Project import skipped for file:///repo: no supported build system found in the project root"
            }
        });
        let other = json!({
            "jsonrpc": "2.0",
            "method": "window/showMessage",
            "params": {"type": 1, "message": "Gradle sync failed"}
        });

        let mgr = MonorepoManager::new(stdin, pending, output.clone());
        assert!(mgr.maybe_downgrade_show_message(&skipped).is_none());

        mgr.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&dir), "name": "mono"}]
        }));
        let downgraded = mgr.maybe_downgrade_show_message(&skipped).unwrap();
        assert_eq!(downgraded["method"], "window/logMessage");
        assert_eq!(downgraded["params"]["type"], 3);
        assert!(downgraded["params"]["message"]
            .as_str()
            .unwrap()
            .contains("[monorepo]"));
        assert!(mgr.maybe_downgrade_show_message(&other).is_none());

        output.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn coalesces_startup_burst_triggers_followup_reload_handles_uri_variants_and_shuts_down() {
        let mono = make_temp_dir("worker");
        for name in ["svc-a", "svc-b", "svc-c"] {
            let dir = mono.join(name);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("settings.gradle.kts"), "").unwrap();
            fs::write(dir.join("src/App.kt"), "fun main() {}").unwrap();
        }
        fs::write(mono.join("svc-a/src/Other.kt"), "class Other").unwrap();

        let (tx, rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let output = Output::start_with_writer(Box::new(io::sink()));

        let mgr = MonorepoManager::with_timings(
            stdin,
            Arc::clone(&pending),
            output.clone(),
            Duration::from_millis(40),
            Duration::from_secs(5),
        );
        mgr.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&mono), "name": "mono"}],
            "initializationOptions": {"phasedImport": true}
        }));
        assert!(mgr.reload_params().is_none());

        // Burst using FILE:// and file://localhost/ variants -> coalesced into 1 reload with both
        let svc_a_uri = path_to_file_uri(&mono.join("svc-a/src/App.kt")).replacen("file://", "FILE://", 1);
        let svc_b_uri = path_to_file_uri(&mono.join("svc-b/src/App.kt"))
            .replacen("file:///", "file://localhost/", 1);
        assert!(mgr.note_opened_uri(&svc_a_uri));
        assert!(mgr.note_opened_uri(&svc_b_uri));
        // Duplicate file in svc-a -> ignored
        assert!(!mgr.note_opened_uri(&path_to_file_uri(&mono.join("svc-a/src/Other.kt"))));

        let first_chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let first_msgs = read_all_lsp(&first_chunk);
        assert_eq!(first_msgs.len(), 1);
        assert_eq!(first_msgs[0]["method"], "intellij/reloadWorkspace");
        assert_eq!(
            first_msgs[0]["params"]["initializationOptions"]["phasedImport"],
            true
        );
        let first_projects = first_msgs[0]["params"]["initializationOptions"]["projects"]
            .as_array()
            .unwrap();
        assert_eq!(first_projects.len(), 2);

        // Open svc-c WHILE reload #1 is still in flight
        assert!(mgr.note_opened_uri(&path_to_file_uri(&mono.join("svc-c/src/App.kt"))));

        // Complete reload #1 -> worker must send follow-up reload #2 containing all 3 projects
        let id1 = first_msgs[0]["id"].as_str().unwrap().to_string();
        pending.complete(&id1, json!({"jsonrpc": "2.0", "id": id1, "result": null}));

        let second_chunk = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let second_msgs = read_all_lsp(&second_chunk);
        assert_eq!(second_msgs[0]["method"], "intellij/reloadWorkspace");
        let second_projects = second_msgs[0]["params"]["initializationOptions"]["projects"]
            .as_array()
            .unwrap();
        assert_eq!(second_projects.len(), 3);

        // reload_params() reflects all 3 projects and preserved base_init_options
        let rp = mgr.reload_params().unwrap();
        assert_eq!(rp["initializationOptions"]["phasedImport"], true);
        assert_eq!(
            rp["initializationOptions"]["projects"]
                .as_array()
                .unwrap()
                .len(),
            3
        );

        // Shutdown while reload #2 is still in flight must return promptly (not block for 5s)
        let start = Instant::now();
        mgr.shutdown();
        assert!(start.elapsed() < Duration::from_secs(1));

        output.shutdown();
        let _ = fs::remove_dir_all(&mono);
    }

    #[test]
    fn worker_handles_timeout_with_cancel_jsonrpc_error_and_stdin_write_failure() {
        let mono = make_temp_dir("errors");
        for name in ["svc-a", "svc-b"] {
            let d = mono.join(name);
            fs::create_dir_all(d.join("src")).unwrap();
            fs::write(d.join("settings.gradle.kts"), "").unwrap();
            fs::write(d.join("src/App.kt"), "fun main() {}").unwrap();
        }

        // 1. Timeout sends $/cancelRequest and worker recovers for next discovery + JSON-RPC error
        let (tx, rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct BufW(Arc<Mutex<Vec<u8>>>);
        impl Write for BufW {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let output = Output::start_with_writer(Box::new(BufW(Arc::clone(&out_buf))));
        let mgr = MonorepoManager::with_timings(
            stdin,
            Arc::clone(&pending),
            output.clone(),
            Duration::from_millis(15),
            Duration::from_millis(60),
        );
        mgr.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&mono), "name": "mono"}]
        }));

        assert!(mgr.note_opened_uri(&path_to_file_uri(&mono.join("svc-a/src/App.kt"))));
        let req1_chunk = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let id1 = read_all_lsp(&req1_chunk)[0]["id"].as_str().unwrap().to_string();
        let cancel_chunk = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let cancel = read_all_lsp(&cancel_chunk);
        assert_eq!(cancel[0]["method"], "$/cancelRequest");
        assert_eq!(cancel[0]["params"]["id"], id1);

        // Next discovery still works and handles JSON-RPC error cleanly
        assert!(mgr.note_opened_uri(&path_to_file_uri(&mono.join("svc-b/src/App.kt"))));
        let req2_chunk = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let id2 = read_all_lsp(&req2_chunk)[0]["id"].as_str().unwrap().to_string();
        pending.complete(
            &id2,
            json!({"jsonrpc": "2.0", "id": id2, "error": {"code": -32000, "message": "sync failed"}}),
        );
        thread::sleep(Duration::from_millis(40));
        mgr.shutdown();
        output.shutdown();

        let logs = read_all_lsp(&out_buf.lock().unwrap());
        assert!(logs.iter().any(|m| {
            m.pointer("/params/message")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("timed out"))
        }));
        assert!(logs.iter().any(|m| {
            m.pointer("/params/message")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("sync failed"))
        }));

        // 2. Stdin write failure logs error and exits worker cleanly
        let fail_stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(FailingWriter))));
        let fail_pending = Arc::new(PendingResponses::new());
        let fail_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let fail_output = Output::start_with_writer(Box::new(BufW(Arc::clone(&fail_buf))));
        let fail_mgr = MonorepoManager::with_timings(
            fail_stdin,
            fail_pending,
            fail_output.clone(),
            Duration::from_millis(10),
            Duration::from_secs(2),
        );
        fail_mgr.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&mono), "name": "mono"}]
        }));
        assert!(fail_mgr.note_opened_uri(&path_to_file_uri(&mono.join("svc-a/src/App.kt"))));
        thread::sleep(Duration::from_millis(60));
        fail_mgr.shutdown();
        fail_output.shutdown();

        let fail_logs = read_all_lsp(&fail_buf.lock().unwrap());
        assert!(fail_logs.iter().any(|m| {
            m.pointer("/params/message")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("failed to send monorepo reload"))
        }));

        let _ = fs::remove_dir_all(&mono);
    }
}

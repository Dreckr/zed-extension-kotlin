//! Lazy monorepo subproject discovery and debounced `intellij/reloadWorkspace` manager.
//!
//! When Zed opens a monorepo root that has no build system directly at its root (and the user has
//! not configured explicit `initializationOptions.projects`), `kotlin-lsp` skips importing the
//! workspace. `MonorepoManager` watches opened file URIs, walks upward strictly below the
//! workspace root to locate the enclosing Gradle or Maven subproject, batches bursts via a short
//! debounce, and triggers `intellij/reloadWorkspace` with the accumulated `projects` list.

#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::{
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

const ROOT_BUILD_FILES: &[&str] = &[
    "settings.gradle.kts",
    "settings.gradle",
    "build.gradle.kts",
    "build.gradle",
    "pom.xml",
    "MODULE.bazel",
    "WORKSPACE",
    "WORKSPACE.bazel",
    "BUILD",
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
}

struct MonorepoState {
    active: bool,
    workspace_roots: Vec<PathBuf>,
    base_init_options: Map<String, Value>,
    discovered: Vec<DiscoveredProject>,
    generation: u64,
    last_change: Option<Instant>,
    shutdown: bool,
    worker_started: bool,
    in_flight_proxy_id: Option<String>,
}

struct MonorepoInner {
    active_flag: AtomicBool,
    state: Mutex<MonorepoState>,
    cvar: Condvar,
    worker_handle: Mutex<Option<thread::JoinHandle<()>>>,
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
                    in_flight_proxy_id: None,
                }),
                cvar: Condvar::new(),
                worker_handle: Mutex::new(None),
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
        let any_root_has_build = workspace_roots.iter().any(|r| has_root_build_system(r));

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

    pub fn note_opened_uri(&self, uri: &str, cache_marker: &str) -> bool {
        if !self.is_active() {
            return false;
        }
        if !cache_marker.is_empty() && uri.contains(cache_marker) {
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

        let should_spawn = {
            let mut st = self.inner.state.lock().unwrap();
            if !st.active || st.shutdown {
                return false;
            }
            if st.discovered.iter().any(|p| p.root == project.root) {
                return false;
            }
            st.discovered.push(project);
            st.generation += 1;
            st.last_change = Some(Instant::now());
            self.inner.cvar.notify_all();
            if !st.worker_started {
                st.worker_started = true;
                true
            } else {
                false
            }
        };

        if should_spawn {
            let inner = Arc::clone(&self.inner);
            if let Ok(handle) = thread::Builder::new()
                .name("kotlin-lsp-monorepo".to_string())
                .spawn(move || run_reload_worker(inner))
            {
                *self.inner.worker_handle.lock().unwrap() = Some(handle);
            }
        }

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
        let in_flight = {
            let mut st = self.inner.state.lock().unwrap();
            st.shutdown = true;
            self.inner.cvar.notify_all();
            st.in_flight_proxy_id.take()
        };
        if let Some(proxy_id) = in_flight {
            self.inner.pending.remove(&proxy_id);
        }
        if let Some(handle) = self.inner.worker_handle.lock().unwrap().take() {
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

        inner.output.send_value(&json!({
            "jsonrpc": "2.0",
            "method": "window/logMessage",
            "params": {
                "type": 3,
                "message": format!("kotlin-lsp-proxy: importing discovered subproject(s): {summary}")
            }
        }));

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

fn extract_workspace_roots(params: &Value) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array) {
        for folder in folders {
            if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                if let Some(path) = file_uri_to_path(uri) {
                    push_unique_root(&mut roots, canonicalize_best_effort(&path));
                }
            }
        }
    }
    if roots.is_empty() {
        if let Some(root_uri) = params.get("rootUri").and_then(Value::as_str) {
            if let Some(path) = file_uri_to_path(root_uri) {
                push_unique_root(&mut roots, canonicalize_best_effort(&path));
            }
        }
    }
    if roots.is_empty() {
        if let Some(root_path) = params
            .get("rootPath")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            push_unique_root(&mut roots, canonicalize_best_effort(Path::new(root_path)));
        }
    }
    roots
}

fn push_unique_root(roots: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !roots.contains(&candidate) {
        roots.push(candidate);
    }
}

pub fn has_root_build_system(root: &Path) -> bool {
    ROOT_BUILD_FILES.iter().any(|file| root.join(file).is_file())
        || root.join(".idea").join("modules.xml").is_file()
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

pub fn find_enclosing_subproject(
    file_path: &Path,
    workspace_roots: &[PathBuf],
) -> Option<DiscoveredProject> {
    let canon_file = canonicalize_best_effort(file_path);

    // Prefer the most specific (longest) workspace root containing this file.
    let ws_root = workspace_roots
        .iter()
        .filter(|root| canon_file.starts_with(root) && canon_file != **root)
        .max_by_key(|root| root.components().count())?;

    // Collect ancestors strictly below `ws_root` in inner-to-outer order.
    let mut ancestors = Vec::new();
    let mut cur = canon_file.parent();
    while let Some(dir) = cur {
        if !dir.starts_with(ws_root) || dir == ws_root {
            break;
        }
        ancestors.push(dir.to_path_buf());
        cur = dir.parent();
    }

    if ancestors.is_empty() {
        return None;
    }

    // Determine owning build family from the innermost (closest) build marker encountered.
    let mut owning_family: Option<&'static str> = None;
    for dir in &ancestors {
        if has_gradle_settings(dir) || has_gradle_build(dir) {
            owning_family = Some("gradle");
            break;
        }
        if has_maven_pom(dir) {
            owning_family = Some("maven");
            break;
        }
    }

    let family = owning_family?;
    let chosen_root = match family {
        "gradle" => {
            // Prefer outermost settings.gradle(.kts) strictly below ws_root; fallback to outermost build.gradle(.kts).
            ancestors
                .iter()
                .rev()
                .find(|d| has_gradle_settings(d))
                .or_else(|| ancestors.iter().rev().find(|d| has_gradle_build(d)))?
                .clone()
        }
        "maven" => ancestors.iter().rev().find(|d| has_maven_pom(d))?.clone(),
        _ => return None,
    };

    Some(DiscoveredProject {
        project_type: family,
        uri: path_to_file_uri(&chosen_root),
        root: chosen_root,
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
    fn detects_root_build_systems_and_respects_explicit_projects() {
        let dir = make_temp_dir("root-detect");
        let (tx, _rx) = mpsc::channel();
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(CaptureWriter { tx }))));
        let pending = Arc::new(PendingResponses::new());
        let output = Output::start_with_writer(Box::new(io::sink()));

        // Empty root -> monorepo mode active
        let mgr = MonorepoManager::new(Arc::clone(&stdin), Arc::clone(&pending), output.clone());
        mgr.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&dir), "name": "mono"}]
        }));
        assert!(mgr.is_active());

        // Explicit initializationOptions.projects -> monorepo mode disabled
        let mgr_explicit =
            MonorepoManager::new(Arc::clone(&stdin), Arc::clone(&pending), output.clone());
        mgr_explicit.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&dir), "name": "mono"}],
            "initializationOptions": {
                "projects": [{"type": "gradle", "path": path_to_file_uri(&dir.join("svc"))}]
            }
        }));
        assert!(!mgr_explicit.is_active());

        // Root with settings.gradle.kts -> monorepo mode disabled
        fs::write(dir.join("settings.gradle.kts"), "").unwrap();
        assert!(has_root_build_system(&dir));
        let mgr_gradle = MonorepoManager::new(stdin, pending, output.clone());
        mgr_gradle.configure_from_initialize(&json!({
            "workspaceFolders": [{"uri": path_to_file_uri(&dir), "name": "repo"}]
        }));
        assert!(!mgr_gradle.is_active());

        output.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_multimodule_gradle_standalone_gradle_maven_mixed_and_spaces() {
        let mono = make_temp_dir("resolve");
        let canon_mono = canonicalize_best_effort(&mono);

        // Multi-module Gradle: mono/svc-a/settings.gradle.kts + mono/svc-a/api/build.gradle.kts
        let svc_a = mono.join("svc-a");
        let svc_a_file = svc_a.join("api/src/main/kotlin/Main.kt");
        fs::create_dir_all(svc_a_file.parent().unwrap()).unwrap();
        fs::write(svc_a.join("settings.gradle.kts"), "").unwrap();
        fs::write(svc_a.join("api/build.gradle.kts"), "").unwrap();
        fs::write(&svc_a_file, "fun main() {}").unwrap();

        let p_a = find_enclosing_subproject(&svc_a_file, std::slice::from_ref(&canon_mono)).unwrap();
        assert_eq!(p_a.project_type, "gradle");
        assert_eq!(p_a.root, canonicalize_best_effort(&svc_a));

        // Standalone Gradle with space in directory name
        let svc_b = mono.join("my svc");
        let svc_b_file = svc_b.join("src/App.kt");
        fs::create_dir_all(svc_b_file.parent().unwrap()).unwrap();
        fs::write(svc_b.join("build.gradle.kts"), "").unwrap();
        fs::write(&svc_b_file, "fun main() {}").unwrap();

        let p_b = find_enclosing_subproject(&svc_b_file, std::slice::from_ref(&canon_mono)).unwrap();
        assert_eq!(p_b.project_type, "gradle");
        assert_eq!(p_b.root, canonicalize_best_effort(&svc_b));
        assert!(p_b.uri.contains("my%20svc"));

        // Multi-module Maven: mono/mvn-a/pom.xml + mono/mvn-a/core/pom.xml
        let mvn_a = mono.join("mvn-a");
        let mvn_file = mvn_a.join("core/src/main/kotlin/Core.kt");
        fs::create_dir_all(mvn_file.parent().unwrap()).unwrap();
        fs::write(mvn_a.join("pom.xml"), "<project/>").unwrap();
        fs::write(mvn_a.join("core/pom.xml"), "<project/>").unwrap();
        fs::write(&mvn_file, "class Core").unwrap();

        let p_mvn = find_enclosing_subproject(&mvn_file, std::slice::from_ref(&canon_mono)).unwrap();
        assert_eq!(p_mvn.project_type, "maven");
        assert_eq!(p_mvn.root, canonicalize_best_effort(&mvn_a));

        // Mixed nesting: mono/outer/pom.xml + mono/outer/gradle-sub/settings.gradle.kts -> gradle-sub
        let outer = mono.join("outer");
        let gradle_sub = outer.join("gradle-sub");
        let mixed_file = gradle_sub.join("src/App.kt");
        fs::create_dir_all(mixed_file.parent().unwrap()).unwrap();
        fs::write(outer.join("pom.xml"), "<project/>").unwrap();
        fs::write(gradle_sub.join("settings.gradle.kts"), "").unwrap();
        fs::write(&mixed_file, "class App").unwrap();

        let p_mixed =
            find_enclosing_subproject(&mixed_file, std::slice::from_ref(&canon_mono)).unwrap();
        assert_eq!(p_mixed.project_type, "gradle");
        assert_eq!(p_mixed.root, canonicalize_best_effort(&gradle_sub));

        // File directly at monorepo root or outside monorepo -> None
        let root_file = mono.join("Loose.kt");
        fs::write(&root_file, "fun main() {}").unwrap();
        assert!(find_enclosing_subproject(&root_file, std::slice::from_ref(&canon_mono)).is_none());
        assert!(find_enclosing_subproject(
            Path::new("/completely/outside/Main.kt"),
            std::slice::from_ref(&canon_mono)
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
    fn coalesces_startup_burst_triggers_followup_reload_and_shuts_down_cleanly() {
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

        // Burst: svc-a + svc-b opened back-to-back -> coalesced into 1 reload with both
        assert!(mgr.note_opened_uri(
            &path_to_file_uri(&mono.join("svc-a/src/App.kt")),
            "kotlin-lsp-sources"
        ));
        assert!(mgr.note_opened_uri(
            &path_to_file_uri(&mono.join("svc-b/src/App.kt")),
            "kotlin-lsp-sources"
        ));
        // Duplicate file in svc-a -> ignored
        assert!(!mgr.note_opened_uri(
            &path_to_file_uri(&mono.join("svc-a/src/Other.kt")),
            "kotlin-lsp-sources"
        ));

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
        assert!(mgr.note_opened_uri(
            &path_to_file_uri(&mono.join("svc-c/src/App.kt")),
            "kotlin-lsp-sources"
        ));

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
}

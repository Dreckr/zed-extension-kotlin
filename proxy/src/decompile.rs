//! Async `decompile` worker pool with priority scheduling, per-URI deduplication,
//! `$/cancelRequest` atomic ownership, and `workspace/symbol` bounding.

#![allow(dead_code)]

use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    lsp::{encode_lsp, write_raw},
    output::Output,
    pending::PendingResponses,
    resolve::{
        collect_decompile_uris, parse_decompile_result, rewrite_response_with_extra,
        ResponseRewriteKind,
    },
    uri_map::UriMap,
};

pub type SharedStdin = Arc<Mutex<Option<Box<dyn Write + Send>>>>;
pub type ActiveRewrites = Arc<Mutex<HashMap<Value, u64>>>;

const WORKER_COUNT: usize = 2;
const DEFAULT_DECOMPILE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_MAX_WORKSPACE_DECOMPILES: usize = 10;
const DEFAULT_WORKSPACE_BUDGET: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    High,
    Low,
}

pub struct RewriteJob {
    pub request_id: Value,
    pub token: u64,
    pub kind: ResponseRewriteKind,
    pub msg: Value,
    pub priority: Priority,
}

pub fn request_cancelled_response(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32800,
            "message": "Request cancelled."
        }
    })
}

struct QueueState {
    high: VecDeque<RewriteJob>,
    low: VecDeque<RewriteJob>,
    shutdown: bool,
}

type InFlightEntry = Arc<(Mutex<Option<Option<String>>>, Condvar)>;

struct CoordinatorInner {
    queue: Mutex<QueueState>,
    queue_cv: Condvar,
    stdin: SharedStdin,
    pending: Arc<PendingResponses>,
    uri_map: UriMap,
    output: Output,
    active: ActiveRewrites,
    cancelled: Mutex<HashSet<u64>>,
    superseded: Mutex<HashSet<u64>>,
    latest_workspace_job: Mutex<Option<u64>>,
    in_flight: Mutex<HashMap<String, InFlightEntry>>,
    decompile_timeout: Duration,
    max_workspace_decompiles: usize,
    workspace_budget: Duration,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct DecompileCoordinator {
    inner: Arc<CoordinatorInner>,
}

impl DecompileCoordinator {
    pub fn new(
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        uri_map: UriMap,
        output: Output,
        active: ActiveRewrites,
    ) -> Self {
        Self::with_limits(
            stdin,
            pending,
            uri_map,
            output,
            active,
            DEFAULT_DECOMPILE_TIMEOUT,
            DEFAULT_MAX_WORKSPACE_DECOMPILES,
            DEFAULT_WORKSPACE_BUDGET,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_limits(
        stdin: SharedStdin,
        pending: Arc<PendingResponses>,
        uri_map: UriMap,
        output: Output,
        active: ActiveRewrites,
        decompile_timeout: Duration,
        max_workspace_decompiles: usize,
        workspace_budget: Duration,
    ) -> Self {
        let inner = Arc::new(CoordinatorInner {
            queue: Mutex::new(QueueState {
                high: VecDeque::new(),
                low: VecDeque::new(),
                shutdown: false,
            }),
            queue_cv: Condvar::new(),
            stdin,
            pending,
            uri_map,
            output,
            active,
            cancelled: Mutex::new(HashSet::new()),
            superseded: Mutex::new(HashSet::new()),
            latest_workspace_job: Mutex::new(None),
            in_flight: Mutex::new(HashMap::new()),
            decompile_timeout,
            max_workspace_decompiles,
            workspace_budget,
            workers: Mutex::new(Vec::with_capacity(WORKER_COUNT)),
        });

        let mut handles = inner.workers.lock().unwrap();
        for _ in 0..WORKER_COUNT {
            let worker_inner = Arc::clone(&inner);
            handles.push(thread::spawn(move || worker_loop(worker_inner)));
        }
        drop(handles);

        Self { inner }
    }

    pub fn submit(&self, job: RewriteJob) {
        self.inner
            .active
            .lock()
            .unwrap()
            .insert(job.request_id.clone(), job.token);

        if job.priority == Priority::Low {
            let mut latest = self.inner.latest_workspace_job.lock().unwrap();
            if let Some(prev) = latest.replace(job.token) {
                self.inner.superseded.lock().unwrap().insert(prev);
            }
        }

        let mut q = self.inner.queue.lock().unwrap();
        if q.shutdown {
            return;
        }
        match job.priority {
            Priority::High => q.high.push_back(job),
            Priority::Low => q.low.push_back(job),
        }
        self.inner.queue_cv.notify_one();
    }

    pub fn cancel_request(&self, request_id: &Value) -> bool {
        let mut active = self.inner.active.lock().unwrap();
        let Some(token) = active.remove(request_id) else {
            return false;
        };
        self.inner.cancelled.lock().unwrap().insert(token);
        drop(active);
        self.inner
            .output
            .send_value(&request_cancelled_response(request_id));
        true
    }

    pub fn shutdown(&self) {
        {
            let mut q = self.inner.queue.lock().unwrap();
            q.shutdown = true;
            q.high.clear();
            q.low.clear();
            self.inner.queue_cv.notify_all();
        }
        self.inner.pending.clear();
        let handles: Vec<JoinHandle<()>> = self.inner.workers.lock().unwrap().drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

fn worker_loop(inner: Arc<CoordinatorInner>) {
    loop {
        let job = {
            let mut q = inner.queue.lock().unwrap();
            loop {
                if let Some(job) = q.high.pop_front().or_else(|| q.low.pop_front()) {
                    break Some(job);
                }
                if q.shutdown {
                    break None;
                }
                q = inner.queue_cv.wait(q).unwrap();
            }
        };

        let Some(job) = job else {
            break;
        };

        process_job(&inner, job);
    }
}

fn is_cancelled(inner: &CoordinatorInner, token: u64) -> bool {
    inner.cancelled.lock().unwrap().contains(&token)
}

fn is_superseded(inner: &CoordinatorInner, token: u64) -> bool {
    inner.superseded.lock().unwrap().contains(&token)
}

fn is_shutdown(inner: &CoordinatorInner) -> bool {
    inner.queue.lock().unwrap().shutdown
}

fn process_job(inner: &CoordinatorInner, mut job: RewriteJob) {
    if is_cancelled(inner, job.token) {
        cleanup_token(inner, job.token);
        return;
    }

    let targets = collect_decompile_uris(&job.msg, job.kind, &inner.uri_map);
    let mut resolved = HashMap::new();
    let started = Instant::now();
    let mut attempted = 0usize;

    for raw_uri in targets {
        if is_cancelled(inner, job.token) || is_shutdown(inner) {
            break;
        }
        if job.priority == Priority::Low {
            if is_superseded(inner, job.token)
                || attempted >= inner.max_workspace_decompiles
                || started.elapsed() >= inner.workspace_budget
            {
                break;
            }
        }
        attempted += 1;

        if let Some(file_uri) = decompile_uri_deduped(inner, &raw_uri) {
            resolved.insert(raw_uri, file_uri);
        }
    }

    let owns_response = {
        let mut active = inner.active.lock().unwrap();
        if active.get(&job.request_id) == Some(&job.token) {
            active.remove(&job.request_id);
            true
        } else {
            false
        }
    };

    if owns_response && !is_cancelled(inner, job.token) {
        let _ = rewrite_response_with_extra(&mut job.msg, job.kind, &inner.uri_map, &resolved);
        inner.output.send_value(&job.msg);
    }

    cleanup_token(inner, job.token);
}

fn cleanup_token(inner: &CoordinatorInner, token: u64) {
    inner.cancelled.lock().unwrap().remove(&token);
    inner.superseded.lock().unwrap().remove(&token);
    let mut latest = inner.latest_workspace_job.lock().unwrap();
    if *latest == Some(token) {
        *latest = None;
    }
}

struct InFlightGuard<'a> {
    inner: &'a CoordinatorInner,
    uri: String,
    entry: InFlightEntry,
    completed: bool,
}

impl<'a> InFlightGuard<'a> {
    fn finish(mut self, result: Option<String>) {
        self.complete_with(result);
        self.completed = true;
    }

    fn complete_with(&self, result: Option<String>) {
        self.inner.in_flight.lock().unwrap().remove(&self.uri);
        let (lock, cv) = &*self.entry;
        let mut slot = lock.lock().unwrap();
        if slot.is_none() {
            *slot = Some(result);
        }
        cv.notify_all();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.complete_with(None);
        }
    }
}

fn decompile_uri_deduped(inner: &CoordinatorInner, raw_uri: &str) -> Option<String> {
    if let Some(cached) = inner.uri_map.lookup_cached_decompiled(raw_uri) {
        return Some(cached);
    }

    let (entry, is_leader) = {
        let mut map = inner.in_flight.lock().unwrap();
        if let Some(existing) = map.get(raw_uri) {
            (Arc::clone(existing), false)
        } else {
            // Re-check cache while holding `in_flight` lock to close the TOCTOU window
            // where a leader just finished caching and removed its in-flight entry.
            if let Some(cached) = inner.uri_map.lookup_cached_decompiled(raw_uri) {
                return Some(cached);
            }
            let created: InFlightEntry = Arc::new((Mutex::new(None), Condvar::new()));
            map.insert(raw_uri.to_string(), Arc::clone(&created));
            (created, true)
        }
    };

    if !is_leader {
        let (lock, cv) = &*entry;
        let mut slot = lock.lock().unwrap();
        let deadline = Instant::now() + inner.decompile_timeout;
        while slot.is_none() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return None;
            };
            let (next_slot, wait_res) = cv.wait_timeout(slot, remaining).unwrap();
            slot = next_slot;
            if wait_res.timed_out() {
                break;
            }
        }
        return slot.clone().flatten();
    }

    let guard = InFlightGuard {
        inner,
        uri: raw_uri.to_string(),
        entry,
        completed: false,
    };
    let result = invoke_decompile_command(inner, raw_uri);
    guard.finish(result.clone());
    result
}

fn invoke_decompile_command(inner: &CoordinatorInner, raw_uri: &str) -> Option<String> {
    let (proxy_id, rx) = inner.pending.register();
    if is_shutdown(inner) {
        inner.pending.remove(&proxy_id);
        return None;
    }
    let request = json!({
        "jsonrpc": "2.0",
        "id": proxy_id,
        "method": "workspace/executeCommand",
        "params": {
            "command": "decompile",
            "arguments": [raw_uri]
        }
    });
    let encoded = encode_lsp(&request);

    let write_ok = {
        let mut guard = inner.stdin.lock().unwrap();
        match guard.as_mut() {
            Some(w) => write_raw(&mut **w, encoded.as_bytes()).is_ok(),
            None => false,
        }
    };
    if !write_ok {
        inner.pending.remove(&proxy_id);
        return None;
    }

    let response = match rx.recv_timeout(inner.decompile_timeout) {
        Ok(resp) => resp,
        Err(_) => {
            inner.pending.remove(&proxy_id);
            lsp_warn!("decompile timed out or aborted for {raw_uri}");
            return None;
        }
    };

    let Some((code, language)) = parse_decompile_result(&response) else {
        lsp_warn!("decompile returned no source for {raw_uri}");
        return None;
    };

    inner
        .uri_map
        .register_decompiled(raw_uri, &code, language.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::{parse_lsp_content, LspReader};
    use std::{
        io::{self, Cursor},
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn parse_all_lsp_messages(bytes: &[u8]) -> Vec<Value> {
        let mut reader = LspReader::new(Cursor::new(bytes));
        let mut out = Vec::new();
        while let Ok(Some(raw)) = reader.read_message() {
            if let Some(v) = parse_lsp_content(&raw) {
                out.push(v);
            }
        }
        out
    }

    type ResponderFn = Arc<dyn Fn(&str, &str) -> Value + Send + Sync>;

    struct MockLspStdin {
        buf: Vec<u8>,
        pending: Arc<PendingResponses>,
        responder: ResponderFn,
        calls: Arc<AtomicUsize>,
    }

    impl MockLspStdin {
        fn new(
            pending: Arc<PendingResponses>,
            calls: Arc<AtomicUsize>,
            responder: ResponderFn,
        ) -> SharedStdin {
            Arc::new(Mutex::new(Some(Box::new(Self {
                buf: Vec::new(),
                pending,
                responder,
                calls,
            }))))
        }
    }

    impl Write for MockLspStdin {
        fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(chunk);
            loop {
                let Some(sep) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    break;
                };
                let header = String::from_utf8_lossy(&self.buf[..sep]);
                let len = header
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let total = sep + 4 + len;
                if self.buf.len() < total {
                    break;
                }
                let msg_bytes = self.buf.drain(..total).collect::<Vec<_>>();
                if let Some(msg) = parse_lsp_content(&msg_bytes) {
                    if msg.get("method").and_then(Value::as_str) == Some("workspace/executeCommand")
                        && msg.pointer("/params/command").and_then(Value::as_str)
                            == Some("decompile")
                    {
                        self.calls.fetch_add(1, Ordering::SeqCst);
                        let id = msg["id"].as_str().unwrap().to_string();
                        let uri = msg["params"]["arguments"][0].as_str().unwrap().to_string();
                        let pending = Arc::clone(&self.pending);
                        let responder = Arc::clone(&self.responder);
                        thread::spawn(move || {
                            let reply = responder(&id, &uri);
                            pending.complete(&id, reply);
                        });
                    }
                }
            }
            Ok(chunk.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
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

    fn wait_for_responses(buf: &Arc<Mutex<Vec<u8>>>, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let msgs = parse_all_lsp_messages(&buf.lock().unwrap());
            if msgs.len() >= count {
                return msgs;
            }
            thread::sleep(Duration::from_millis(10));
        }
        parse_all_lsp_messages(&buf.lock().unwrap())
    }

    #[test]
    fn decompiles_binary_location_and_caches_with_language_extension() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-1-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(|id, _uri| {
                json!({"jsonrpc":"2.0","id":id,"result":{"code":"package kotlin\nclass Boolean","language":"kotlin"}})
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::new(
            stdin,
            Arc::clone(&pending),
            uri_map.clone(),
            output.clone(),
            active,
        );

        let raw_uri = "jar:///opt/kotlin/util-8.jar!/kotlin/kotlin.kotlin_builtins";
        coord.submit(RewriteJob {
            request_id: json!(1),
            token: 1,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":1,"result":[{"uri": raw_uri}]}),
            priority: Priority::High,
        });

        let msgs = wait_for_responses(&out_buf, 1);
        coord.shutdown();
        output.shutdown();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(msgs.len(), 1);
        let rewritten = msgs[0]["result"][0]["uri"].as_str().unwrap();
        assert!(rewritten.starts_with("file://"));
        assert!(rewritten.ends_with(".kt"));
        assert_eq!(
            uri_map.lookup_original_uri(rewritten).as_deref(),
            Some(raw_uri)
        );

        cleanup_dir(&root);
    }

    #[test]
    fn deduplicates_concurrent_decompile_requests_for_same_uri() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-2-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(|id, _uri| {
                thread::sleep(Duration::from_millis(40));
                json!({"jsonrpc":"2.0","id":id,"result":{"code":"class Shared","language":"kotlin"}})
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::new(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
        );

        let raw_uri = "jar:///opt/libs/shared.jar!/pkg/Shared.class";
        for id in [1, 2] {
            coord.submit(RewriteJob {
                request_id: json!(id),
                token: id,
                kind: ResponseRewriteKind::Locations,
                msg: json!({"jsonrpc":"2.0","id":id,"result":[{"uri": raw_uri}]}),
                priority: Priority::High,
            });
        }

        let msgs = wait_for_responses(&out_buf, 2);
        coord.shutdown();
        output.shutdown();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(msgs.len(), 2);
        for msg in &msgs {
            let u = msg["result"][0]["uri"].as_str().unwrap();
            assert!(u.starts_with("file://") && u.ends_with(".kt"));
        }

        cleanup_dir(&root);
    }

    #[test]
    fn cancel_request_emits_single_32800_and_suppresses_worker_response() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-3-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let gate_bg = Arc::clone(&gate);
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(move |id, _uri| {
                let (lock, cv) = &*gate_bg;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                json!({"jsonrpc":"2.0","id":id,"result":{"code":"class Slow","language":"kotlin"}})
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::new(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
        );

        let raw_uri = "jar:///opt/libs/slow.jar!/pkg/Slow.class";
        coord.submit(RewriteJob {
            request_id: json!(42),
            token: 1,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":42,"result":[{"uri": raw_uri}]}),
            priority: Priority::High,
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        assert!(coord.cancel_request(&json!(42)));
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        coord.shutdown();
        output.shutdown();

        let msgs = parse_all_lsp_messages(&out_buf.lock().unwrap());
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["id"], 42);
        assert_eq!(msgs[0]["error"]["code"], -32800);

        cleanup_dir(&root);
    }

    #[test]
    fn workspace_symbol_superseding_and_cap_flushes_without_dropping() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-4-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(|id, uri| {
                thread::sleep(Duration::from_millis(10));
                json!({"jsonrpc":"2.0","id":id,"result":{"code":format!("// {uri}"),"language":"kotlin"}})
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::with_limits(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
            Duration::from_secs(5),
            10,
            Duration::from_secs(2),
        );

        let items1: Vec<Value> = (0..12)
            .map(|i| json!({"name": format!("S{i}"), "location": {"uri": format!("jar:///a.jar!/p/S{i}.class")}}))
            .collect();
        coord.submit(RewriteJob {
            request_id: json!(101),
            token: 1,
            kind: ResponseRewriteKind::WorkspaceSymbols,
            msg: json!({"jsonrpc":"2.0","id":101,"result":items1}),
            priority: Priority::Low,
        });
        let items2 =
            vec![json!({"name": "Fresh", "location": {"uri": "jar:///b.jar!/p/Fresh.class"}})];
        coord.submit(RewriteJob {
            request_id: json!(102),
            token: 2,
            kind: ResponseRewriteKind::WorkspaceSymbols,
            msg: json!({"jsonrpc":"2.0","id":102,"result":items2}),
            priority: Priority::Low,
        });

        let msgs = wait_for_responses(&out_buf, 2);
        coord.shutdown();
        output.shutdown();

        assert_eq!(msgs.len(), 2);
        let r101 = msgs.iter().find(|m| m["id"] == 101).unwrap();
        let r102 = msgs.iter().find(|m| m["id"] == 102).unwrap();
        assert!(r101.get("result").is_some());
        assert!(r101.get("error").is_none());
        assert!(r102["result"][0]["location"]["uri"]
            .as_str()
            .unwrap()
            .ends_with(".kt"));
        assert!(calls.load(Ordering::SeqCst) <= 11);

        cleanup_dir(&root);
    }

    #[test]
    fn transient_decompile_error_leaves_uri_untouched_and_retries_next_time() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-5-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(move |id, _uri| {
                if calls_bg.load(Ordering::SeqCst) == 1 {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"indexing"}})
                } else {
                    json!({"jsonrpc":"2.0","id":id,"result":{"code":"class Flaky","language":"kotlin"}})
                }
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::new(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
        );

        let raw_uri = "jar:///opt/libs/flaky.jar!/pkg/Flaky.class";
        coord.submit(RewriteJob {
            request_id: json!(1),
            token: 1,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":1,"result":[{"uri": raw_uri}]}),
            priority: Priority::High,
        });
        let first = wait_for_responses(&out_buf, 1);
        assert_eq!(first[0]["result"][0]["uri"], raw_uri);

        coord.submit(RewriteJob {
            request_id: json!(2),
            token: 2,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":2,"result":[{"uri": raw_uri}]}),
            priority: Priority::High,
        });
        let both = wait_for_responses(&out_buf, 2);
        coord.shutdown();
        output.shutdown();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let second = both.iter().find(|m| m["id"] == 2).unwrap();
        let u = second["result"][0]["uri"].as_str().unwrap();
        assert!(u.starts_with("file://") && u.ends_with(".kt"));

        cleanup_dir(&root);
    }

    #[test]
    fn shutdown_unblocks_blocked_worker_immediately_without_waiting_full_timeout() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-6-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        // Mock never completes the pending response (simulates hung/exiting server)
        struct BlackholeStdin(Arc<AtomicUsize>);
        impl Write for BlackholeStdin {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if buf.windows(9).any(|w| w == b"decompile") {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let stdin: SharedStdin = Arc::new(Mutex::new(Some(Box::new(BlackholeStdin(Arc::clone(&calls))))));
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::with_limits(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
            Duration::from_secs(30),
            10,
            Duration::from_secs(2),
        );

        coord.submit(RewriteJob {
            request_id: json!(99),
            token: 1,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":99,"result":[{"uri":"jar:///hung.jar!/p/Hung.class"}]}),
            priority: Priority::High,
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }

        let t0 = Instant::now();
        coord.shutdown();
        output.shutdown();
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "shutdown blocked for {:?}",
            t0.elapsed()
        );

        cleanup_dir(&root);
    }

    #[test]
    fn workspace_symbol_cap_stops_at_max_without_superseding() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-cap-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(|id, uri| {
                json!({"jsonrpc":"2.0","id":id,"result":{"code":format!("// {uri}"),"language":"kotlin"}})
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::with_limits(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
            Duration::from_secs(5),
            10,
            Duration::from_secs(5),
        );

        let items: Vec<Value> = (0..12)
            .map(|i| json!({"name": format!("C{i}"), "location": {"uri": format!("jar:///cap.jar!/p/C{i}.class")}}))
            .collect();
        coord.submit(RewriteJob {
            request_id: json!(201),
            token: 1,
            kind: ResponseRewriteKind::WorkspaceSymbols,
            msg: json!({"jsonrpc":"2.0","id":201,"result":items}),
            priority: Priority::Low,
        });

        let msgs = wait_for_responses(&out_buf, 1);
        coord.shutdown();
        output.shutdown();

        assert_eq!(calls.load(Ordering::SeqCst), 10);
        let arr = msgs[0]["result"].as_array().unwrap();
        let rewritten_count = arr
            .iter()
            .filter(|s| s["location"]["uri"].as_str().unwrap().starts_with("file://"))
            .count();
        assert_eq!(rewritten_count, 10);
        assert_eq!(
            arr[10]["location"]["uri"].as_str().unwrap(),
            "jar:///cap.jar!/p/C10.class"
        );
        assert_eq!(
            arr[11]["location"]["uri"].as_str().unwrap(),
            "jar:///cap.jar!/p/C11.class"
        );

        cleanup_dir(&root);
    }

    #[test]
    fn decompile_timeout_cleans_up_pending_and_in_flight_for_subsequent_retry() {
        let root = std::env::temp_dir().join(format!("kotlin-dec-to-{}", std::process::id()));
        cleanup_dir(&root);
        let uri_map = UriMap::new(root.join("kotlin-lsp-sources"));
        let pending = Arc::new(PendingResponses::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_bg = Arc::clone(&calls);
        let stdin = MockLspStdin::new(
            Arc::clone(&pending),
            Arc::clone(&calls),
            Arc::new(move |id, _uri| {
                if calls_bg.load(Ordering::SeqCst) == 1 {
                    // Exceed the 60ms timeout on first attempt
                    thread::sleep(Duration::from_millis(150));
                }
                json!({"jsonrpc":"2.0","id":id,"result":{"code":"class RetryOk","language":"kotlin"}})
            }),
        );
        let out_buf = Arc::new(Mutex::new(Vec::new()));
        let output = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&out_buf))));
        let active = Arc::new(Mutex::new(HashMap::new()));
        let coord = DecompileCoordinator::with_limits(
            stdin,
            Arc::clone(&pending),
            uri_map,
            output.clone(),
            active,
            Duration::from_millis(60),
            10,
            Duration::from_secs(2),
        );

        let raw_uri = "jar:///opt/libs/timeout.jar!/pkg/RetryOk.class";
        coord.submit(RewriteJob {
            request_id: json!(1),
            token: 1,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":1,"result":[{"uri": raw_uri}]}),
            priority: Priority::High,
        });
        let first = wait_for_responses(&out_buf, 1);
        assert_eq!(first[0]["result"][0]["uri"], raw_uri);

        // Retry after timeout must not be stuck on stale in_flight or pending entry
        coord.submit(RewriteJob {
            request_id: json!(2),
            token: 2,
            kind: ResponseRewriteKind::Locations,
            msg: json!({"jsonrpc":"2.0","id":2,"result":[{"uri": raw_uri}]}),
            priority: Priority::High,
        });
        let both = wait_for_responses(&out_buf, 2);
        coord.shutdown();
        output.shutdown();

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let second = both.iter().find(|m| m["id"] == 2).unwrap();
        let u = second["result"][0]["uri"].as_str().unwrap();
        assert!(u.starts_with("file://") && u.ends_with(".kt"));

        cleanup_dir(&root);
    }
}

//! Proxy-orchestrated Gradle/Maven test debug launcher for JUnit & Kotest.
//!
//! When Zed launches a Kotlin debug session with `"testMode": true`, `TestDebugProcess` resolves
//! the enclosing Gradle or Maven project (working in both single repos and monorepos), allocates
//! an ephemeral loopback JDWP port, spawns Gradle (via a temporary `--init-script` that disables
//! UP-TO-DATE caching on `Test` tasks, injects `-agentlib:jdwp`, and passes `kotest.filter.tests`)
//! or Maven (`-Dmaven.surefire.debug`), streams build/test output into Zed's Debug Console as DAP
//! `output` events, waits for `Listening for transport dt_socket`, and cleans up the child process
//! and temporary init script on `Drop`.

#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::{
    collections::VecDeque,
    fs,
    io::{self, BufRead, BufReader},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    lsp::{encode_lsp, write_raw},
    uri_map::canonicalize_best_effort,
};

pub const DEFAULT_TEST_READY_TIMEOUT: Duration = Duration::from_secs(180);
const JDWP_READY_MARKER: &str = "Listening for transport dt_socket at address:";
const MAX_TAIL_LINES: usize = 15;

static INIT_SCRIPT_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestLaunchSpec {
    pub file: PathBuf,
    pub test_class: Option<String>,
    pub test_outer_class: Option<String>,
    pub test_method: Option<String>,
    pub kotest_name: Option<String>,
    pub test_row: Option<usize>,
    pub vm_args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl TestLaunchSpec {
    pub fn from_dap_arguments(args: &Map<String, Value>) -> Result<Self, String> {
        let raw_file = args
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('$'))
            .ok_or_else(|| "Kotlin test debug launch requires a resolved 'file' path".to_string())?;

        let file = if Path::new(raw_file).is_absolute() {
            PathBuf::from(raw_file)
        } else if let Some(cwd) = args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Path::new(cwd).join(raw_file)
        } else {
            PathBuf::from(raw_file)
        };

        let clean_opt = |key: &str| -> Option<String> {
            args.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('$'))
                .map(str::to_owned)
        };

        let test_class = clean_opt("testClass");
        let test_outer_class = clean_opt("testOuterClass");
        let test_method = clean_opt("testMethod").map(|m| m.replace('`', ""));
        let kotest_name = args
            .get("kotestName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.starts_with("$ZED_"))
            .map(str::to_owned);

        let test_row = match args.get("testRow") {
            Some(Value::Number(n)) => n.as_u64().map(|v| v as usize).filter(|&v| v > 0),
            Some(Value::String(s)) => s.trim().parse::<usize>().ok().filter(|&v| v > 0),
            _ => None,
        };

        let vm_args = args
            .get("vmArgs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let env = args
            .get("env")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|vs| (k.clone(), vs.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        Ok(Self {
            file,
            test_class,
            test_outer_class,
            test_method,
            kotest_name,
            test_row,
            vm_args,
            env,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestBuildKind {
    Gradle,
    Maven,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestProject {
    pub kind: TestBuildKind,
    pub root: PathBuf,
    pub module: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTestTarget {
    pub class_fqn: String,
    pub method: Option<String>,
    pub kotest_filter: Option<String>,
}

pub struct TestDebugProcess {
    child: Mutex<Option<Child>>,
    port: u16,
    init_script_path: Option<PathBuf>,
    stopped: Arc<AtomicBool>,
}

impl TestDebugProcess {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn start(
        spec: &TestLaunchSpec,
        client_write: Arc<Mutex<TcpStream>>,
        shutdown: Arc<AtomicBool>,
        ready_timeout: Duration,
    ) -> Result<Self, String> {
        let project = resolve_test_project(&spec.file).ok_or_else(|| {
            format!(
                "No Gradle or Maven build system found above '{}'",
                spec.file.display()
            )
        })?;
        let source = fs::read_to_string(&spec.file).unwrap_or_default();
        let target = resolve_test_target(spec, &source)?;
        let port = allocate_ephemeral_port()
            .map_err(|e| format!("Failed to allocate ephemeral JDWP port: {e}"))?;

        let (mut cmd, init_script_path) = build_test_command(&project, &target, spec, port)?;
        Self::spawn_and_await(
            &mut cmd,
            port,
            init_script_path,
            client_write,
            shutdown,
            ready_timeout,
        )
    }

    fn spawn_and_await(
        cmd: &mut Command,
        port: u16,
        init_script_path: Option<PathBuf>,
        client_write: Arc<Mutex<TcpStream>>,
        shutdown: Arc<AtomicBool>,
        ready_timeout: Duration,
    ) -> Result<Self, String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                if let Some(p) = &init_script_path {
                    let _ = fs::remove_file(p);
                }
                return Err(format!("Failed to start test runner process: {err}"));
            }
        };

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        #[derive(Default)]
        struct ReadyState {
            jdwp_ready: bool,
            closed_streams: usize,
            tail: VecDeque<String>,
        }

        let expected_streams = stdout.is_some() as usize + stderr.is_some() as usize;
        let ready = Arc::new((Mutex::new(ReadyState::default()), Condvar::new()));
        let stopped = Arc::new(AtomicBool::new(false));

        for (stream_opt, category) in [
            (stdout.map(|s| Box::new(s) as Box<dyn io::Read + Send>), "stdout"),
            (stderr.map(|s| Box::new(s) as Box<dyn io::Read + Send>), "stderr"),
        ] {
            let Some(reader_stream) = stream_opt else {
                continue;
            };
            let cw = Arc::clone(&client_write);
            let ready_bg = Arc::clone(&ready);
            let stopped_bg = Arc::clone(&stopped);
            let _ = thread::Builder::new()
                .name(format!("kotlin-dap-test-{category}"))
                .spawn(move || {
                    let mut buf_reader = BufReader::new(reader_stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match buf_reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if !stopped_bg.load(Ordering::Acquire) {
                                    emit_dap_output(&cw, category, &line);
                                }
                                let mut st = ready_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                                if !st.jdwp_ready {
                                    let trimmed = line.trim_end();
                                    if !trimmed.is_empty() {
                                        if st.tail.len() >= MAX_TAIL_LINES {
                                            st.tail.pop_front();
                                        }
                                        st.tail.push_back(trimmed.to_string());
                                    }
                                    if line.contains(JDWP_READY_MARKER) {
                                        st.jdwp_ready = true;
                                        ready_bg.1.notify_all();
                                    }
                                }
                            }
                        }
                    }
                    let mut st = ready_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                    st.closed_streams += 1;
                    ready_bg.1.notify_all();
                });
        }

        let deadline = Instant::now() + ready_timeout;
        let wait_result: Result<(), String> = {
            let mut st = ready.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.jdwp_ready {
                    break Ok(());
                }
                if shutdown.load(Ordering::Acquire) {
                    break Err("Test debug launch cancelled: proxy is shutting down".to_string());
                }
                if st.closed_streams >= expected_streams {
                    let status = child.try_wait().ok().flatten();
                    let detail = if st.tail.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "\n{}",
                            st.tail.iter().cloned().collect::<Vec<_>>().join("\n")
                        )
                    };
                    break Err(format!(
                        "Test build exited ({:?}) before JDWP debugger became ready{detail}",
                        status
                    ));
                }
                let now = Instant::now();
                if now >= deadline {
                    break Err(format!(
                        "Timed out after {}s waiting for test JVM to open JDWP on port {port}",
                        ready_timeout.as_secs()
                    ));
                }
                let step = (deadline - now).min(Duration::from_millis(200));
                let (guard, _) = ready
                    .1
                    .wait_timeout(st, step)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
            }
        };

        let proc = Self {
            child: Mutex::new(Some(child)),
            port,
            init_script_path,
            stopped,
        };

        match wait_result {
            Ok(()) => Ok(proc),
            Err(err) => {
                drop(proc);
                Err(err)
            }
        }
    }
}

impl Drop for TestDebugProcess {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(mut child) = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            #[cfg(unix)]
            {
                let pid = child.id();
                let _ = Command::new("kill")
                    .args(["-TERM", &format!("-{pid}")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            #[cfg(windows)]
            {
                let pid = child.id();
                let _ = Command::new("taskkill")
                    .args(["/pid", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = self.init_script_path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn emit_dap_output(client_write: &Arc<Mutex<TcpStream>>, category: &str, text: &str) {
    let evt = encode_lsp(&json!({
        "seq": 0,
        "type": "event",
        "event": "output",
        "body": {
            "category": category,
            "output": text
        }
    }));
    if let Ok(mut guard) = client_write.lock() {
        let _ = write_raw(&mut *guard, evt.as_bytes());
    }
}

fn allocate_ephemeral_port() -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn has_gradle_root_marker(dir: &Path) -> bool {
    dir.join("gradlew").is_file()
        || dir.join("gradlew.bat").is_file()
        || dir.join("settings.gradle.kts").is_file()
        || dir.join("settings.gradle").is_file()
}

fn has_gradle_build_marker(dir: &Path) -> bool {
    dir.join("build.gradle.kts").is_file() || dir.join("build.gradle").is_file()
}

fn has_maven_pom(dir: &Path) -> bool {
    dir.join("pom.xml").is_file()
}

pub fn resolve_test_project(file_path: &Path) -> Option<TestProject> {
    let canon = canonicalize_best_effort(file_path);
    let mut cur = if canon.is_dir() {
        Some(canon.as_path())
    } else {
        canon.parent()
    };

    let mut gradle_mod: Option<PathBuf> = None;
    let mut gradle_root: Option<PathBuf> = None;
    let mut maven_mod: Option<PathBuf> = None;
    let mut maven_root: Option<PathBuf> = None;
    let mut owning_kind: Option<TestBuildKind> = None;

    while let Some(dir) = cur {
        let g_root = has_gradle_root_marker(dir);
        let g_build = has_gradle_build_marker(dir);
        let m_pom = has_maven_pom(dir);

        if owning_kind.is_none() {
            if g_root || g_build {
                owning_kind = Some(TestBuildKind::Gradle);
            } else if m_pom {
                owning_kind = Some(TestBuildKind::Maven);
            }
        }

        match owning_kind {
            Some(TestBuildKind::Gradle) => {
                if m_pom && !g_root && !g_build {
                    break;
                }
                if gradle_mod.is_none() && g_build {
                    gradle_mod = Some(dir.to_path_buf());
                }
                if g_root {
                    gradle_root = Some(dir.to_path_buf());
                    break;
                }
            }
            Some(TestBuildKind::Maven) => {
                if (g_root || g_build) && !m_pom {
                    break;
                }
                if m_pom {
                    if maven_mod.is_none() {
                        maven_mod = Some(dir.to_path_buf());
                    }
                    maven_root = Some(dir.to_path_buf());
                }
            }
            None => {}
        }

        cur = dir.parent();
    }

    match owning_kind? {
        TestBuildKind::Gradle => {
            let root = gradle_root.or_else(|| gradle_mod.clone())?;
            let module = gradle_mod.and_then(|m| {
                if m == root {
                    None
                } else {
                    m.strip_prefix(&root).ok().map(|rel| {
                        rel.components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join(":")
                    })
                }
            });
            Some(TestProject {
                kind: TestBuildKind::Gradle,
                root,
                module,
            })
        }
        TestBuildKind::Maven => {
            let root = maven_root?;
            let module = maven_mod.and_then(|m| {
                if m == root {
                    None
                } else {
                    m.strip_prefix(&root).ok().map(|rel| {
                        rel.components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/")
                    })
                }
            });
            Some(TestProject {
                kind: TestBuildKind::Maven,
                root,
                module,
            })
        }
    }
}

pub fn resolve_test_target(spec: &TestLaunchSpec, source: &str) -> Result<ResolvedTestTarget, String> {
    let pkg = extract_package_name(source);

    let (kotest_cls, kotest_filter) = if let Some(ref kname) = spec.kotest_name {
        let (enclosing_cls, chain) = extract_kotest_context(source, spec.test_row, kname);
        (enclosing_cls, Some(build_kotest_filter_regex(&chain)))
    } else {
        (None, None)
    };

    let simple_class = spec
        .test_class
        .clone()
        .or(kotest_cls)
        .or_else(|| {
            spec.file
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .ok_or_else(|| "Unable to determine test class name".to_string())?;

    let full_simple = match &spec.test_outer_class {
        Some(outer) if !outer.is_empty() => format!("{outer}${simple_class}"),
        _ => simple_class,
    };

    let class_fqn = match pkg {
        Some(p) => format!("{p}.{full_simple}"),
        None => full_simple,
    };

    Ok(ResolvedTestTarget {
        class_fqn,
        method: spec.test_method.clone(),
        kotest_filter,
    })
}

fn build_test_command(
    project: &TestProject,
    target: &ResolvedTestTarget,
    spec: &TestLaunchSpec,
    port: u16,
) -> Result<(Command, Option<PathBuf>), String> {
    match project.kind {
        TestBuildKind::Gradle => {
            let init_script_content = render_gradle_init_script(
                port,
                target.kotest_filter.as_deref(),
                &spec.vm_args,
                &spec.env,
            );
            let init_path = write_temp_init_script(&init_script_content)
                .map_err(|e| format!("Failed to write temporary Gradle init script: {e}"))?;

            let task = match &project.module {
                Some(m) if !m.is_empty() => format!(":{m}:test"),
                _ => "test".to_string(),
            };
            let filter = match &target.method {
                Some(method) => format!("{}.{method}", target.class_fqn),
                None => target.class_fqn.clone(),
            };

            let wrapper = gradle_program(&project.root);
            let mut cmd = Command::new(wrapper);
            cmd.current_dir(&project.root)
                .arg(task)
                .arg("--tests")
                .arg(filter)
                .arg("--init-script")
                .arg(&init_path)
                .arg("--console=plain");
            if let Some(ref kf) = target.kotest_filter {
                cmd.env("kotest_filter_tests", kf);
            }
            for (k, v) in &spec.env {
                cmd.env(k, v);
            }
            Ok((cmd, Some(init_path)))
        }
        TestBuildKind::Maven => {
            let wrapper = maven_program(&project.root);
            let mut cmd = Command::new(wrapper);
            cmd.current_dir(&project.root);
            if let Some(m) = &project.module {
                if !m.is_empty() {
                    cmd.arg("-pl").arg(m);
                }
            }
            let filter = match &target.method {
                Some(method) => format!("{}#{method}", target.class_fqn),
                None => target.class_fqn.clone(),
            };
            let jdwp_arg = format!(
                "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:{port}"
            );
            cmd.arg("test")
                .arg(format!("-Dtest={filter}"))
                .arg(format!("-Dmaven.surefire.debug={jdwp_arg}"));
            if let Some(ref kf) = target.kotest_filter {
                cmd.arg(format!("-Dkotest.filter.tests={kf}"));
                cmd.env("kotest_filter_tests", kf);
            }
            if !spec.vm_args.is_empty() {
                cmd.arg(format!("-DargLine={}", spec.vm_args.join(" ")));
            }
            for (k, v) in &spec.env {
                cmd.env(k, v);
            }
            Ok((cmd, None))
        }
    }
}

fn gradle_program(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let bat = root.join("gradlew.bat");
        if bat.is_file() {
            return bat;
        }
    }
    #[cfg(not(windows))]
    {
        let sh = root.join("gradlew");
        if sh.is_file() {
            return sh;
        }
    }
    PathBuf::from("gradle")
}

fn maven_program(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let cmd = root.join("mvnw.cmd");
        if cmd.is_file() {
            return cmd;
        }
    }
    #[cfg(not(windows))]
    {
        let sh = root.join("mvnw");
        if sh.is_file() {
            return sh;
        }
    }
    PathBuf::from("mvn")
}

fn write_temp_init_script(content: &str) -> io::Result<PathBuf> {
    use std::io::Write;
    let dir = std::env::temp_dir().join("kotlin-lsp-dap-init");
    fs::create_dir_all(&dir)?;
    let seq = INIT_SCRIPT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("debug-test-{}-{seq}.init.gradle", std::process::id()));
    let _ = fs::remove_file(&path);
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
    };
    #[cfg(not(unix))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    Ok(path)
}

fn groovy_single_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

pub fn render_gradle_init_script(
    port: u16,
    kotest_filter: Option<&str>,
    vm_args: &[String],
    env: &[(String, String)],
) -> String {
    let jdwp = format!(
        "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:{port}"
    );
    let mut body = String::new();
    body.push_str("allprojects { proj ->\n");
    body.push_str("    proj.tasks.withType(org.gradle.api.tasks.testing.Test).configureEach { t ->\n");
    body.push_str("        t.outputs.upToDateWhen { false }\n");
    body.push_str("        t.maxParallelForks = 1\n");
    body.push_str("        t.testLogging.showStandardStreams = true\n");
    body.push_str("        if (t.metaClass.respondsTo(t, 'getDebugOptions')) {\n");
    body.push_str("            t.debug = true\n");
    body.push_str("            def opts = t.debugOptions\n");
    body.push_str("            opts.enabled.set(true)\n");
    body.push_str("            if (opts.metaClass.respondsTo(opts, 'getHost')) {\n");
    body.push_str("                opts.host.set('127.0.0.1')\n");
    body.push_str("            }\n");
    body.push_str(&format!("            opts.port.set({port})\n"));
    body.push_str("            opts.server.set(true)\n");
    body.push_str("            opts.suspend.set(true)\n");
    body.push_str("        } else {\n");
    body.push_str(&format!(
        "            t.jvmArgs({})\n",
        groovy_single_quoted(&jdwp)
    ));
    body.push_str("        }\n");
    for arg in vm_args {
        if !arg.trim().is_empty() {
            body.push_str(&format!("        t.jvmArgs({})\n", groovy_single_quoted(arg)));
        }
    }
    if let Some(kf) = kotest_filter {
        let q = groovy_single_quoted(kf);
        body.push_str(&format!("        t.systemProperty('kotest.filter.tests', {q})\n"));
        body.push_str(&format!("        t.environment('kotest_filter_tests', {q})\n"));
    }
    for (k, v) in env {
        body.push_str(&format!(
            "        t.environment({}, {})\n",
            groovy_single_quoted(k),
            groovy_single_quoted(v)
        ));
    }
    body.push_str("    }\n");
    body.push_str("}\n");
    body
}

fn extract_package_name(source: &str) -> Option<String> {
    let clean = strip_comments_preserving_lines(source);
    for line in clean.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("package ")
            .or_else(|| trimmed.strip_prefix("package\t"))
        {
            let pkg = rest
                .trim_start()
                .split([' ', '\t', ';', '\r'])
                .next()
                .unwrap_or("")
                .replace('`', "");
            if !pkg.is_empty() {
                return Some(pkg);
            }
        }
    }
    None
}

fn strip_comments_preserving_lines(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
    let mut in_raw_string = false;
    let mut in_string = false;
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
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

const KOTEST_CALL_NAMES: &[&str] = &[
    "test", "context", "should", "describe", "it", "given", "Given", "When", "`when`", "then",
    "Then", "and", "And", "feature", "scenario", "expect",
];

const KOTEST_WORD_OPS: &[&str] = &["should", "Should", "When", "`when`"];

fn parse_double_quoted_at(s: &str) -> Option<(String, usize)> {
    let rest = s.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some((out, 1 + idx + 1));
        } else {
            out.push(ch);
        }
    }
    None
}

fn extract_top_level_class_name(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut esc = false;
    while i < bytes.len() {
        if in_str {
            if esc {
                esc = false;
            } else if bytes[i] == b'\\' {
                esc = true;
            } else if bytes[i] == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        let prev_ok = i == 0
            || !line[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
        if prev_ok {
            if let Some(after_kw) = line[i..].strip_prefix("class") {
                if after_kw.starts_with(char::is_whitespace) {
                    let rest = after_kw.trim_start();
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn extract_kotest_line_label(line: &str) -> Option<String> {
    let trimmed = line.trim();
    // 1. Call style: describe("calc") { ... }, `when`("paying") { ... }, etc.
    for kw in KOTEST_CALL_NAMES {
        if let Some(after_kw) = trimmed.strip_prefix(kw) {
            let after_ws = after_kw.trim_start();
            if let Some(after_open) = after_ws.strip_prefix('(') {
                if let Some((label, _)) = parse_double_quoted_at(after_open.trim_start()) {
                    return Some(label);
                }
            }
        }
    }
    // 2. String-first styles: "group" - {, "ctx" should {, "leaf" {
    if trimmed.starts_with('"') {
        if let Some((label, consumed)) = parse_double_quoted_at(trimmed) {
            let tail = trimmed[consumed..].trim_start();
            if tail.starts_with('{') || tail.starts_with('-') {
                return Some(label);
            }
            for op in KOTEST_WORD_OPS {
                if let Some(after_op) = tail.strip_prefix(op) {
                    if after_op.trim_start().starts_with('{') {
                        return Some(label);
                    }
                }
            }
        }
    }
    None
}

pub fn extract_kotest_context(
    source: &str,
    target_row_1based: Option<usize>,
    target_name: &str,
) -> (Option<String>, Vec<String>) {
    let clean = strip_comments_preserving_lines(source);
    let mut depth = 0usize;
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut enclosing_class: Option<String> = None;

    for (idx, line) in clean.lines().enumerate() {
        let row = idx + 1;
        if depth == 0 {
            if let Some(cls) = extract_top_level_class_name(line) {
                enclosing_class = Some(cls);
            }
        }

        if let Some(target_row) = target_row_1based {
            if row == target_row {
                break;
            }
        }

        let label_on_line = extract_kotest_line_label(line);
        if target_row_1based.is_none() && label_on_line.as_deref() == Some(target_name) {
            break;
        }

        let prev_depth = depth;
        let bytes = line.as_bytes();
        let mut in_str = false;
        let mut esc = false;
        for &b in bytes {
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    in_str = false;
                }
                continue;
            }
            match b {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    stack.retain(|(d, _)| *d <= depth);
                }
                _ => {}
            }
        }

        if let Some(lbl) = label_on_line {
            if depth > prev_depth {
                stack.push((depth, lbl));
            }
        }
    }

    let mut chain: Vec<String> = stack.into_iter().map(|(_, s)| s).collect();
    if !target_name.is_empty() {
        chain.push(target_name.to_string());
    }
    (enclosing_class, chain)
}

pub fn extract_kotest_ancestor_chain(
    source: &str,
    target_row_1based: usize,
    target_name: &str,
) -> Vec<String> {
    extract_kotest_context(source, Some(target_row_1based), target_name).1
}

fn escape_kotest_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len() + 8);
    for ch in seg.chars() {
        if ch == ',' || ch == '*' {
            // Avoid Kotest's `.split(",")` and `.replace("*", ".*?")`
            out.push('.');
        } else if ".^$+?()[]{}|\\".contains(ch) {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn build_kotest_filter_regex(chain: &[String]) -> String {
    if chain.is_empty() {
        return "*".to_string();
    }
    let mut alts = Vec::with_capacity(chain.len() + 1);
    let mut prefix = String::new();
    for seg in chain {
        let piece = format!("*{}(?: should| When)?", escape_kotest_segment(seg));
        if prefix.is_empty() {
            prefix = piece;
        } else {
            prefix = format!("{prefix} -- {piece}");
        }
        alts.push(prefix.clone());
    }
    // Also match descendants when the clicked item is a test group (describe/context/given/...)
    alts.push(format!("{prefix} -- *"));
    format!("^(?:{})$", alts.join("|"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kotlin-test-runner-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extracts_kotest_ancestors_and_enclosing_class_across_styles() {
        let src = r#"package com.example

class CalcSpec : DescribeSpec({
    describe("calculator") {
        context("addition (a + b), $1 * 2") {
            it("adds two numbers") {
                // body
            }
            it("adds zero") {
            }
        }
    }
})

class WalletSpec : BehaviorSpec({
    given("a wallet") {
        `when`("paying") {
            then("succeeds") {
            }
        }
    }
})

class FreeTreeSpec : FreeSpec({
    "outer group" - {
        "inner test" {
        }
    }
})

class WordCalcSpec : WordSpec({
    "calculator" should {
        "add numbers" {
        }
    }
})
"#;

        let (cls1, chain1) = extract_kotest_context(src, Some(6), "adds two numbers");
        assert_eq!(cls1.as_deref(), Some("CalcSpec"));
        assert_eq!(
            chain1,
            vec!["calculator", "addition (a + b), $1 * 2", "adds two numbers"]
        );
        let regex1 = build_kotest_filter_regex(&chain1);
        assert!(!regex1.contains(','));
        assert!(regex1.contains(r"addition \(a \+ b\). \$1 . 2"));

        let (cls2, chain2) = extract_kotest_context(src, Some(18), "succeeds");
        assert_eq!(cls2.as_deref(), Some("WalletSpec"));
        assert_eq!(chain2, vec!["a wallet", "paying", "succeeds"]);

        let (cls3, chain3) = extract_kotest_context(src, Some(26), "inner test");
        assert_eq!(cls3.as_deref(), Some("FreeTreeSpec"));
        assert_eq!(chain3, vec!["outer group", "inner test"]);

        let (cls4, chain4) = extract_kotest_context(src, Some(33), "add numbers");
        assert_eq!(cls4.as_deref(), Some("WordCalcSpec"));
        assert_eq!(chain4, vec!["calculator", "add numbers"]);
    }

    #[test]
    fn resolves_gradle_and_maven_projects_in_single_and_monorepo_layouts() {
        let root = make_temp_dir("projects");

        // Monorepo Gradle multi-module
        let svc = root.join("svc-a");
        let kt = svc.join("api/src/test/kotlin/ApiTest.kt");
        fs::create_dir_all(kt.parent().unwrap()).unwrap();
        fs::write(svc.join("settings.gradle.kts"), "").unwrap();
        fs::write(svc.join("api/build.gradle.kts"), "").unwrap();
        fs::write(&kt, "").unwrap();

        let gp = resolve_test_project(&kt).unwrap();
        assert_eq!(gp.kind, TestBuildKind::Gradle);
        assert_eq!(gp.root, canonicalize_best_effort(&svc));
        assert_eq!(gp.module.as_deref(), Some("api"));

        // Multi-module Maven
        let mvn = root.join("mvn-a");
        let mkt = mvn.join("core/src/test/kotlin/CoreTest.kt");
        fs::create_dir_all(mkt.parent().unwrap()).unwrap();
        fs::write(mvn.join("pom.xml"), "<project/>").unwrap();
        fs::write(mvn.join("core/pom.xml"), "<project/>").unwrap();
        fs::write(&mkt, "").unwrap();

        let mp = resolve_test_project(&mkt).unwrap();
        assert_eq!(mp.kind, TestBuildKind::Maven);
        assert_eq!(mp.root, canonicalize_best_effort(&mvn));
        assert_eq!(mp.module.as_deref(), Some("core"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn renders_gradle_init_script_with_escaping_and_up_to_date_disabled() {
        let script = render_gradle_init_script(
            54321,
            Some("^(?:*calc's \\$1)$"),
            &["-Xmx1g".to_string()],
            &[("FOO".to_string(), "bar's".to_string())],
        );
        assert!(script.contains("t.outputs.upToDateWhen { false }"));
        assert!(script.contains("t.maxParallelForks = 1"));
        assert!(script.contains("t.testLogging.showStandardStreams = true"));
        assert!(script.contains("opts.port.set(54321)"));
        assert!(script.contains("if (opts.metaClass.respondsTo(opts, 'getHost'))"));
        assert!(script.contains("address=127.0.0.1:54321"));
        assert!(script.contains("t.jvmArgs('-Xmx1g')"));
        assert!(script.contains("t.systemProperty('kotest.filter.tests', '^(?:*calc\\'s \\\\$1)$')"));
        assert!(script.contains("t.environment('kotest_filter_tests', '^(?:*calc\\'s \\\\$1)$')"));
        assert!(script.contains("t.environment('FOO', 'bar\\'s')"));
    }

    #[test]
    #[cfg(unix)]
    fn streams_dap_output_detects_jdwp_readiness_handles_build_failure_and_cleans_up() {
        use crate::lsp::{parse_lsp_content, LspReader};
        use std::io::BufReader as StdBufReader;

        let dir = make_temp_dir("spawn");
        let init_file = dir.join("temp.init.gradle");
        fs::write(&init_file, "// temp").unwrap();

        // Loopback pair to capture DAP output events emitted to Zed
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let client_write = Arc::new(Mutex::new(TcpStream::connect(addr).unwrap()));
        let (peer_read, _) = listener.accept().unwrap();
        peer_read
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let mut ok_cmd = Command::new("/bin/sh");
        ok_cmd.arg("-c").arg(
            "echo '> Task :test'; echo 'Listening for transport dt_socket at address: 51234'; sleep 30",
        );

        let shutdown = Arc::new(AtomicBool::new(false));
        let proc = TestDebugProcess::spawn_and_await(
            &mut ok_cmd,
            51234,
            Some(init_file.clone()),
            Arc::clone(&client_write),
            Arc::clone(&shutdown),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(proc.port(), 51234);

        let mut reader = LspReader::new(StdBufReader::new(peer_read));
        let mut outputs = Vec::new();
        for _ in 0..2 {
            let raw = reader.read_message().unwrap().unwrap();
            let msg = parse_lsp_content(&raw).unwrap();
            assert_eq!(msg["event"], "output");
            outputs.push(msg["body"]["output"].as_str().unwrap().to_string());
        }
        assert!(outputs.iter().any(|l| l.contains("> Task :test")));
        assert!(outputs.iter().any(|l| l.contains("Listening for transport dt_socket")));

        // Dropping TestDebugProcess kills child and removes temp init script
        drop(proc);
        assert!(!init_file.exists());

        // Early build failure before JDWP readiness returns descriptive Err and removes init script
        let init_file2 = dir.join("temp2.init.gradle");
        fs::write(&init_file2, "// temp2").unwrap();
        let mut fail_cmd = Command::new("/bin/sh");
        fail_cmd
            .arg("-c")
            .arg("echo 'e: Main.kt:1:1 Unresolved reference' >&2; exit 1");
        let err = TestDebugProcess::spawn_and_await(
            &mut fail_cmd,
            51235,
            Some(init_file2.clone()),
            client_write,
            shutdown,
            Duration::from_secs(5),
        )
        .err()
        .expect("should fail on compile error");
        assert!(err.contains("Unresolved reference"));
        assert!(!init_file2.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}

use zed_extension_api::{
    self as zed,
    serde_json::{self, json, Map, Value},
    DebugConfig, DebugRequest, DebugScenario, StartDebuggingRequestArgumentsRequest, TaskTemplate,
};

pub const ADAPTER_NAME: &str = "Kotlin";
pub const LOCATOR_NAME: &str = "kotlin";
pub const BRIDGE_FILE_ENV: &str = "KOTLIN_LSP_PROXY_BRIDGE_FILE";

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeInfo {
    pub port: u16,
    pub token: String,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn normalize_path_key(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    // Strip WASI leading `/C:/...`
    if s.len() >= 3
        && s.as_bytes()[0] == b'/'
        && s.as_bytes()[1].is_ascii_alphabetic()
        && s.as_bytes()[2] == b':'
    {
        s.remove(0);
    }
    // Lowercase Windows drive letter for consistent comparison/hashing
    if s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
        let lower = (s.as_bytes()[0] as char).to_ascii_lowercase();
        s.replace_range(0..1, &lower.to_string());
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

fn is_normalized_abs(path: &str) -> bool {
    path.starts_with('/')
        || (path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
}

pub fn bridge_file_relative_path(worktree_root: &str) -> String {
    let norm = normalize_path_key(worktree_root);
    let hash = fnv1a_64(norm.as_bytes());
    format!("proxy-bridge/bridge-{hash:016x}.json")
}

pub fn parse_bridge_info(json_str: &str) -> Result<BridgeInfo, String> {
    let val: Value = serde_json::from_str(json_str)
        .map_err(|e| format!("Invalid kotlin-lsp-proxy bridge file: {e}"))?;
    let port_u64 = val
        .get("port")
        .and_then(Value::as_u64)
        .filter(|&p| p > 0 && p <= u16::MAX as u64)
        .ok_or_else(|| "Bridge file missing valid 'port'".to_string())?;
    let token = val
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Bridge file missing valid 'token'".to_string())?
        .to_string();
    Ok(BridgeInfo {
        port: port_u64 as u16,
        token,
    })
}

pub fn parse_start_debug_response(body: &[u8]) -> Result<u16, String> {
    let val: Value = serde_json::from_slice(body)
        .map_err(|e| format!("Invalid response from kotlin-lsp-proxy bridge: {e}"))?;
    if let Some(err) = val.get("error").and_then(Value::as_str) {
        return Err(format!("kotlin-lsp-proxy bridge error: {err}"));
    }
    let port_u64 = val
        .get("port")
        .and_then(Value::as_u64)
        .filter(|&p| p > 0 && p <= u16::MAX as u64)
        .ok_or_else(|| format!("Bridge did not return a valid DAP port: {val}"))?;
    Ok(port_u64 as u16)
}

pub fn parse_dap_request_kind(
    config: &Value,
) -> Result<StartDebuggingRequestArgumentsRequest, String> {
    match config.get("request").and_then(Value::as_str) {
        Some("launch") => Ok(StartDebuggingRequestArgumentsRequest::Launch),
        Some("attach") => Ok(StartDebuggingRequestArgumentsRequest::Attach),
        Some(other) => Err(format!(
            "Unsupported Kotlin debug request kind '{other}': expected 'launch' or 'attach'"
        )),
        None => Err("Kotlin debug configuration missing required 'request' field ('launch' or 'attach')".to_string()),
    }
}

pub fn strip_worktree_prefix(file_path: &str, worktree_root: &str) -> Option<String> {
    let norm_file = normalize_path_key(file_path);
    if !is_normalized_abs(&norm_file) {
        return Some(norm_file);
    }
    let norm_root = normalize_path_key(worktree_root);
    let prefix = if norm_root.ends_with('/') {
        norm_root
    } else {
        format!("{norm_root}/")
    };
    norm_file.strip_prefix(&prefix).map(str::to_owned)
}

fn strip_kotlin_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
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

fn extract_package_name(clean_source: &str) -> Option<String> {
    for line in clean_source.lines() {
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
        }
    }
    None
}

fn extract_file_jvm_name(clean_source: &str) -> Option<String> {
    let idx = clean_source.find("@file:")?;
    let after_file = clean_source[idx + "@file:".len()..].trim_start();
    let after_ann = after_file
        .strip_prefix("JvmName")
        .or_else(|| after_file.strip_prefix("kotlin.jvm.JvmName"))?;
    let after_open = after_ann.trim_start().strip_prefix('(')?.trim_start();
    let after_quote = after_open.strip_prefix('"')?;
    let end_quote = after_quote.find('"')?;
    let name = after_quote[..end_quote].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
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

    let mut sanitized = String::with_capacity(stem.len() + 2);
    for (idx, ch) in stem.chars().enumerate() {
        let valid = if idx == 0 {
            ch.is_alphabetic() || ch == '_' || ch == '$'
        } else {
            ch.is_alphanumeric() || ch == '_' || ch == '$'
        };
        let mapped = if valid { ch } else { '_' };
        if idx == 0 {
            sanitized.push(mapped.to_ascii_uppercase());
        } else {
            sanitized.push(mapped);
        }
    }
    sanitized.push_str("Kt");
    Some(sanitized)
}

pub fn derive_kotlin_main_class(file_path: &str, source: &str) -> Option<String> {
    let clean = strip_kotlin_comments(source);
    let pkg = extract_package_name(&clean);
    let class_name =
        extract_file_jvm_name(&clean).or_else(|| kotlin_file_facade_name(file_path))?;
    Some(match pkg {
        Some(p) => format!("{p}.{class_name}"),
        None => class_name,
    })
}

pub fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            has_token = true;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                current.push(ch);
            }
            has_token = true;
            continue;
        }

        match ch {
            '\\' => {
                escaped = true;
                has_token = true;
            }
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            c if c.is_whitespace() => {
                if has_token {
                    words.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        words.push(current);
    }
    words
}

pub fn normalize_dap_config(
    config: Value,
    request_kind: StartDebuggingRequestArgumentsRequest,
    worktree_root: &str,
    read_file: impl FnOnce(&str) -> Option<String>,
) -> Result<Value, String> {
    let mut obj = match config {
        Value::Object(map) => map,
        _ => return Err("Kotlin debug configuration must be a JSON object".to_string()),
    };

    for field in ["args", "vmArgs"] {
        if let Some(Value::String(s)) = obj.get(field) {
            let parts = split_shell_words(s)
                .into_iter()
                .map(Value::String)
                .collect();
            obj.insert(field.to_string(), Value::Array(parts));
        }
    }

    match request_kind {
        StartDebuggingRequestArgumentsRequest::Launch => {
            let has_main_class = obj
                .get("mainClass")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_main_class {
                if let Some(file) = obj
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.contains('$'))
                    .map(str::to_owned)
                {
                    if let Some(rel) = strip_worktree_prefix(&file, worktree_root) {
                        if let Some(source) = read_file(&rel) {
                            if let Some(main_class) = derive_kotlin_main_class(&file, &source) {
                                obj.insert("mainClass".to_string(), Value::String(main_class));
                            }
                        }
                    }
                }
            }

            let has_cwd = obj
                .get("cwd")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_cwd && !worktree_root.trim().is_empty() {
                obj.insert("cwd".to_string(), Value::String(worktree_root.to_string()));
            }
        }
        StartDebuggingRequestArgumentsRequest::Attach => {
            let valid_port = obj
                .get("port")
                .and_then(Value::as_u64)
                .is_some_and(|p| p > 0 && p <= u16::MAX as u64);
            if !valid_port {
                return Err(
                    "Kotlin attach debug configuration requires a valid integer 'port' (1..=65535)"
                        .to_string(),
                );
            }
        }
    }

    Ok(Value::Object(obj))
}

pub fn build_scenario_from_config(config: DebugConfig) -> Result<DebugScenario, String> {
    let mut cfg = Map::new();
    match config.request {
        DebugRequest::Launch(launch) => {
            cfg.insert("request".to_string(), Value::String("launch".to_string()));
            if launch.program.ends_with(".kt") || launch.program.ends_with(".kts") {
                cfg.insert("file".to_string(), Value::String(launch.program));
            } else if !launch.program.trim().is_empty() {
                cfg.insert("mainClass".to_string(), Value::String(launch.program));
            }
            if !launch.args.is_empty() {
                cfg.insert(
                    "args".to_string(),
                    Value::Array(launch.args.into_iter().map(Value::String).collect()),
                );
            }
            if let Some(cwd) = launch.cwd {
                if !cwd.trim().is_empty() {
                    cfg.insert("cwd".to_string(), Value::String(cwd));
                }
            }
            if !launch.envs.is_empty() {
                let env_obj: Map<String, Value> = launch
                    .envs
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect();
                cfg.insert("env".to_string(), Value::Object(env_obj));
            }
        }
        DebugRequest::Attach(_) => {
            cfg.insert("request".to_string(), Value::String("attach".to_string()));
            cfg.insert("port".to_string(), json!(5005));
        }
    }

    Ok(DebugScenario {
        label: config.label,
        adapter: ADAPTER_NAME.to_string(),
        build: None,
        config: Value::Object(cfg).to_string(),
        tcp_connection: None,
    })
}

pub fn create_locator_scenario(
    locator_name: &str,
    build_task: &TaskTemplate,
    resolved_label: &str,
    debug_adapter_name: &str,
) -> Option<DebugScenario> {
    if locator_name != LOCATOR_NAME || debug_adapter_name != ADAPTER_NAME {
        return None;
    }

    let is_main_task = build_task.label == "run main"
        || build_task.command.contains(":run")
        || build_task.command.contains("gradlew run")
        || build_task.command.contains("exec:java")
        || build_task.command.contains("kotlin \"$ZED_FILE\"");

    if !is_main_task {
        return None;
    }

    Some(DebugScenario {
        label: resolved_label.to_string(),
        adapter: ADAPTER_NAME.to_string(),
        build: None,
        config: json!({
            "request": "launch",
            "file": "$ZED_FILE"
        })
        .to_string(),
        tcp_connection: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use zed::{AttachRequest, DebugRequest, LaunchRequest};

    #[test]
    fn bridge_file_relative_path_normalizes_separators_trailing_slashes_and_windows_drives() {
        let a = bridge_file_relative_path("/Users/dev/proj");
        let b = bridge_file_relative_path("/Users/dev/proj/");
        assert_eq!(a, b);
        assert!(a.starts_with("proxy-bridge/bridge-"));
        assert!(a.ends_with(".json"));

        let win1 = bridge_file_relative_path(r"C:\Users\dev\proj\");
        let win2 = bridge_file_relative_path("/c:/Users/dev/proj");
        assert_eq!(win1, win2);

        let other = bridge_file_relative_path("/Users/dev/other");
        assert_ne!(a, other);
    }

    #[test]
    fn parses_bridge_info_and_start_debug_response_errors_first() {
        let info = parse_bridge_info(r#"{"port":54321,"token":"abcdef","pid":99}"#).unwrap();
        assert_eq!(
            info,
            BridgeInfo {
                port: 54321,
                token: "abcdef".to_string()
            }
        );
        assert!(parse_bridge_info(r#"{"port":0,"token":"abc"}"#).is_err());
        assert!(parse_bridge_info(r#"{"port":54321,"token":""}"#).is_err());
        assert!(parse_bridge_info("not json").is_err());

        assert_eq!(
            parse_start_debug_response(br#"{"port":58104}"#).unwrap(),
            58104
        );
        let err = parse_start_debug_response(br#"{"error":"Unauthorized"}"#).unwrap_err();
        assert!(err.contains("Unauthorized"));
        assert!(parse_start_debug_response(br#"{"port":0}"#).is_err());
        assert!(parse_start_debug_response(b"invalid").is_err());
    }

    #[test]
    fn parses_dap_request_kind_strictly() {
        assert!(matches!(
            parse_dap_request_kind(&json!({"request": "launch"})),
            Ok(StartDebuggingRequestArgumentsRequest::Launch)
        ));
        assert!(matches!(
            parse_dap_request_kind(&json!({"request": "attach"})),
            Ok(StartDebuggingRequestArgumentsRequest::Attach)
        ));
        assert!(parse_dap_request_kind(&json!({})).is_err());
        assert!(parse_dap_request_kind(&json!({"request": "unknown"})).is_err());
    }

    #[test]
    fn strips_worktree_prefix_across_unix_windows_wasi_and_relative_paths() {
        assert_eq!(
            strip_worktree_prefix("/Users/dev/proj/src/Main.kt", "/Users/dev/proj").as_deref(),
            Some("src/Main.kt")
        );
        assert_eq!(
            strip_worktree_prefix(r"C:\Users\dev\proj\src\Main.kt", r"/c:/Users/dev/proj/")
                .as_deref(),
            Some("src/Main.kt")
        );
        assert_eq!(
            strip_worktree_prefix("src/Main.kt", "/Users/dev/proj").as_deref(),
            Some("src/Main.kt")
        );
        assert_eq!(
            strip_worktree_prefix("/other/Main.kt", "/Users/dev/proj"),
            None
        );
    }

    #[test]
    fn derives_kotlin_main_class_handling_comments_backticks_jvm_name_and_hyphens() {
        let src = "/* package fake */\n// package also.fake\npackage com.ex.app // comment\nfun main() {}\n";
        assert_eq!(
            derive_kotlin_main_class("/work/src/Main.kt", src).as_deref(),
            Some("com.ex.app.MainKt")
        );

        let backtick_src = "package com.`in`.app;\r\nfun main() {}\r\n";
        assert_eq!(
            derive_kotlin_main_class("/work/src/my-app.kt", backtick_src).as_deref(),
            Some("com.in.app.My_appKt")
        );

        let jvm_name_src = "@file:JvmName(\"CustomEntry\")\npackage demo\nfun main() {}\n";
        assert_eq!(
            derive_kotlin_main_class("/work/src/Main.kt", jvm_name_src).as_deref(),
            Some("demo.CustomEntry")
        );

        assert_eq!(
            derive_kotlin_main_class("/work/hello.kt", "fun main() {}").as_deref(),
            Some("HelloKt")
        );
    }

    #[test]
    fn splits_shell_words_with_quotes_and_normalizes_launch_and_attach_configs() {
        assert_eq!(
            split_shell_words(r#"--flag "hello world" 'a b' plain"#),
            vec!["--flag", "hello world", "a b", "plain"]
        );

        let mut read_called = false;
        let normalized = normalize_dap_config(
            json!({
                "request": "launch",
                "file": "/work/proj/src/Main.kt",
                "args": "--name \"hello world\"",
                "vmArgs": "-Xmx2g -Dfoo=bar"
            }),
            StartDebuggingRequestArgumentsRequest::Launch,
            "/work/proj",
            |rel| {
                read_called = true;
                assert_eq!(rel, "src/Main.kt");
                Some("package demo\nfun main() {}\n".to_string())
            },
        )
        .unwrap();
        assert!(read_called);
        assert_eq!(normalized["mainClass"], "demo.MainKt");
        assert_eq!(normalized["file"], "/work/proj/src/Main.kt");
        assert_eq!(normalized["args"], json!(["--name", "hello world"]));
        assert_eq!(normalized["vmArgs"], json!(["-Xmx2g", "-Dfoo=bar"]));
        assert_eq!(normalized["cwd"], "/work/proj");

        let mut called_unsub = false;
        let unsub = normalize_dap_config(
            json!({"request": "launch", "file": "$ZED_FILE"}),
            StartDebuggingRequestArgumentsRequest::Launch,
            "/work/proj",
            |_| {
                called_unsub = true;
                None
            },
        )
        .unwrap();
        assert!(!called_unsub);
        assert!(unsub.get("mainClass").is_none());

        assert!(normalize_dap_config(
            json!({"request": "attach", "port": 5005}),
            StartDebuggingRequestArgumentsRequest::Attach,
            "/work/proj",
            |_| None
        )
        .is_ok());
        assert!(normalize_dap_config(
            json!({"request": "attach", "port": 0}),
            StartDebuggingRequestArgumentsRequest::Attach,
            "/work/proj",
            |_| None
        )
        .is_err());
        assert!(normalize_dap_config(
            json!({"request": "attach"}),
            StartDebuggingRequestArgumentsRequest::Attach,
            "/work/proj",
            |_| None
        )
        .is_err());
    }

    #[test]
    fn builds_scenarios_from_debug_config_and_locator() {
        let launch_file = build_scenario_from_config(DebugConfig {
            label: "Run Main".to_string(),
            adapter: ADAPTER_NAME.to_string(),
            request: DebugRequest::Launch(LaunchRequest {
                program: "/work/src/Main.kt".to_string(),
                cwd: Some("/work".to_string()),
                args: vec!["--verbose".to_string()],
                envs: vec![("K".to_string(), "V".to_string())],
            }),
            stop_on_entry: None,
        })
        .unwrap();
        let cfg: Value = serde_json::from_str(&launch_file.config).unwrap();
        assert_eq!(cfg["request"], "launch");
        assert_eq!(cfg["file"], "/work/src/Main.kt");
        assert_eq!(cfg["args"], json!(["--verbose"]));
        assert_eq!(cfg["env"], json!({"K": "V"}));

        let launch_class = build_scenario_from_config(DebugConfig {
            label: "Run Class".to_string(),
            adapter: ADAPTER_NAME.to_string(),
            request: DebugRequest::Launch(LaunchRequest {
                program: "com.ex.MainKt".to_string(),
                cwd: None,
                args: vec![],
                envs: vec![],
            }),
            stop_on_entry: None,
        })
        .unwrap();
        let cfg2: Value = serde_json::from_str(&launch_class.config).unwrap();
        assert_eq!(cfg2["mainClass"], "com.ex.MainKt");
        assert!(cfg2.get("env").is_none());

        let attach = build_scenario_from_config(DebugConfig {
            label: "Attach JVM".to_string(),
            adapter: ADAPTER_NAME.to_string(),
            request: DebugRequest::Attach(AttachRequest { process_id: None }),
            stop_on_entry: None,
        })
        .unwrap();
        let cfg3: Value = serde_json::from_str(&attach.config).unwrap();
        assert_eq!(cfg3["request"], "attach");
        assert_eq!(cfg3["port"], 5005);

        let main_task = TaskTemplate {
            label: "run main".to_string(),
            command: "./gradlew run".to_string(),
            args: vec![],
            env: vec![],
            cwd: None,
        };
        let loc = create_locator_scenario(LOCATOR_NAME, &main_task, "Debug main", ADAPTER_NAME)
            .expect("locator matches run main");
        assert_eq!(loc.adapter, ADAPTER_NAME);
        assert!(loc.build.is_none());
        let loc_cfg: Value = serde_json::from_str(&loc.config).unwrap();
        assert_eq!(loc_cfg["request"], "launch");
        assert_eq!(loc_cfg["file"], "$ZED_FILE");

        let test_task = TaskTemplate {
            label: "test FooTest".to_string(),
            command: "./gradlew test --tests FooTest".to_string(),
            args: vec![],
            env: vec![],
            cwd: None,
        };
        assert!(
            create_locator_scenario(LOCATOR_NAME, &test_task, "Debug test", ADAPTER_NAME).is_none()
        );
        assert!(
            create_locator_scenario("other", &main_task, "Debug main", ADAPTER_NAME).is_none()
        );
        assert!(
            create_locator_scenario(LOCATOR_NAME, &main_task, "Debug main", "Java").is_none()
        );
    }
}

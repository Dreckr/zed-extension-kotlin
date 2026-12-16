//! One-shot DAP TCP relay rewriting `adapterID` -> `"intellij_jvm"` and library source paths.

#![allow(dead_code)]

use serde_json::Value;
use std::{
    io::{self, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    lsp::{contains_subslice, encode_lsp, parse_lsp_content, write_raw, LspReader},
    resolve::{resolve_uri_sync, SyncResolve},
    uri_map::{file_uri_to_path, path_to_file_uri, UriMap},
};

pub const INTELLIJ_JVM_ADAPTER_ID: &str = "intellij_jvm";
pub const DEFAULT_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(50);

pub fn spawn_one_shot_relay(
    target_port: u16,
    uri_map: UriMap,
    shutdown: Arc<AtomicBool>,
    accept_timeout: Duration,
) -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let relay_port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    thread::Builder::new()
        .name("kotlin-lsp-dap-relay".to_string())
        .spawn(move || {
            run_one_shot_relay(listener, target_port, uri_map, shutdown, accept_timeout);
        })?;

    Ok(relay_port)
}

fn run_one_shot_relay(
    listener: TcpListener,
    target_port: u16,
    uri_map: UriMap,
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
    let Ok(mut client_write) = client.try_clone() else {
        return;
    };
    let Ok(server_read) = server.try_clone() else {
        return;
    };
    let Ok(mut server_write) = server.try_clone() else {
        return;
    };

    let uri_map_c2s = uri_map.clone();
    let client_for_s2c_shutdown = client.try_clone().ok();
    let server_for_c2s_shutdown = server.try_clone().ok();

    let c2s = thread::Builder::new()
        .name("kotlin-lsp-dap-c2s".to_string())
        .spawn(move || {
            let mut reader = LspReader::new(BufReader::new(client_read));
            while let Ok(Some(raw)) = reader.read_message() {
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
            if let Some(s) = server_for_c2s_shutdown {
                let _ = s.shutdown(Shutdown::Both);
            }
            let _ = client.shutdown(Shutdown::Both);
        });

    let s2c = thread::Builder::new()
        .name("kotlin-lsp-dap-s2c".to_string())
        .spawn(move || {
            let mut reader = LspReader::new(BufReader::new(server_read));
            while let Ok(Some(raw)) = reader.read_message() {
                let res = match rewrite_dap_server_message(&raw, &uri_map) {
                    Some(msg) => {
                        let encoded = encode_lsp(&msg);
                        write_raw(&mut client_write, encoded.as_bytes())
                    }
                    None => write_raw(&mut client_write, &raw),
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
}

pub fn rewrite_dap_client_message(raw: &[u8], uri_map: &UriMap) -> Option<Value> {
    let maybe_init = contains_subslice(raw, b"\"initialize\"");
    let maybe_cached = contains_subslice(raw, uri_map.cache_marker().as_bytes());
    if !maybe_init && !maybe_cached {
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
        Some("setBreakpoints") => {
            let source = msg
                .pointer_mut("/arguments/source")
                .and_then(Value::as_object_mut)?;
            let path = source.get("path").and_then(Value::as_str)?;
            let file_uri = if path.starts_with("file://") {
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
    if !contains_subslice(raw, b"\"stackTrace\"") {
        return None;
    }
    let maybe_archive = contains_subslice(raw, b"jar:")
        || contains_subslice(raw, b"jrt:")
        || contains_subslice(raw, b".jar!/")
        || contains_subslice(raw, b".zip!/");
    if !maybe_archive {
        return None;
    }

    let mut msg = parse_lsp_content(raw)?;
    if msg.get("type").and_then(Value::as_str) != Some("response")
        || msg.get("command").and_then(Value::as_str) != Some("stackTrace")
    {
        return None;
    }

    let frames = msg
        .pointer_mut("/body/stackFrames")
        .and_then(Value::as_array_mut)?;

    let mut rewritten = false;
    for frame in frames {
        let Some(source) = frame.get_mut("source").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(path) = source.get("path").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if let SyncResolve::Resolved(file_uri) = resolve_uri_sync(&path, uri_map) {
            if let Some(local_path) = file_uri_to_path(&file_uri) {
                source.insert(
                    "path".to_string(),
                    Value::String(local_path.to_string_lossy().into_owned()),
                );
                source.remove("sourceReference");
                rewritten = true;
            }
        }
    }

    rewritten.then_some(msg)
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

        // Already-shutdown relay exits promptly
        shutdown.store(true, Ordering::Release);
        let _ = spawn_one_shot_relay(server_port, map, shutdown, Duration::from_secs(5)).unwrap();

        cleanup_dir(&root);
    }
}

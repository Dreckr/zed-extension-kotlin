//! One-shot DAP TCP relay rewriting `adapterID` -> `"intellij_jvm"` and library source paths.

#![allow(dead_code)]

use serde_json::Value;
use std::{
    io::{self, BufReader},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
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
            let mut clean_eof = false;
            loop {
                match reader.read_message() {
                    Ok(Some(raw)) => {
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
                    Ok(None) => {
                        clean_eof = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if clean_eof {
                if let Some(s) = server_for_c2s_shutdown {
                    let _ = s.shutdown(Shutdown::Write);
                }
            } else {
                if let Some(s) = server_for_c2s_shutdown {
                    let _ = s.shutdown(Shutdown::Both);
                }
                let _ = client.shutdown(Shutdown::Both);
            }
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
    let maybe_launch = contains_subslice(raw, b"\"launch\"");
    let maybe_cached = contains_subslice(raw, uri_map.cache_marker().as_bytes());
    if !maybe_init && !maybe_launch && !maybe_cached {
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
        Some("launch") => {
            let args = msg.get_mut("arguments").and_then(Value::as_object_mut)?;
            let has_main_class = args
                .get("mainClass")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if has_main_class {
                return None;
            }
            let file = args
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains('$'))?
                .to_string();
            let disk_path = if Path::new(&file).is_absolute() {
                PathBuf::from(&file)
            } else if let Some(cwd) = args
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Path::new(cwd).join(&file)
            } else {
                PathBuf::from(&file)
            };
            let source = std::fs::read_to_string(&disk_path).ok()?;
            let main_class = derive_kotlin_main_class(&file, &source)?;
            args.insert("mainClass".to_string(), Value::String(main_class));
            Some(msg)
        }
        Some("setBreakpoints") => {
            let source = msg
                .pointer_mut("/arguments/source")
                .and_then(Value::as_object_mut)?;
            let path = source.get("path").and_then(Value::as_str)?;
            let file_uri = if path
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
            {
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
    let maybe_uri = contains_subslice_ignore_ascii_case(raw, b"file://")
        || contains_subslice_ignore_ascii_case(raw, b"jar:")
        || contains_subslice_ignore_ascii_case(raw, b"jrt:")
        || contains_subslice_ignore_ascii_case(raw, b".jar!/")
        || contains_subslice_ignore_ascii_case(raw, b".zip!/");
    if !maybe_uri {
        return None;
    }

    let mut msg = parse_lsp_content(raw)?;
    let msg_type = msg.get("type").and_then(Value::as_str)?;
    let mut rewritten = false;

    match msg_type {
        "response" => match msg.get("command").and_then(Value::as_str) {
            Some("stackTrace") => {
                if let Some(frames) = msg
                    .pointer_mut("/body/stackFrames")
                    .and_then(Value::as_array_mut)
                {
                    for frame in frames {
                        if let Some(source) = frame.get_mut("source").and_then(Value::as_object_mut)
                        {
                            rewritten |= rewrite_dap_source_object(source, uri_map);
                        }
                    }
                }
            }
            Some("scopes") => {
                if let Some(scopes) = msg
                    .pointer_mut("/body/scopes")
                    .and_then(Value::as_array_mut)
                {
                    for scope in scopes {
                        if let Some(source) = scope.get_mut("source").and_then(Value::as_object_mut)
                        {
                            rewritten |= rewrite_dap_source_object(source, uri_map);
                        }
                    }
                }
            }
            Some("setBreakpoints" | "setFunctionBreakpoints" | "setExceptionBreakpoints") => {
                if let Some(bps) = msg
                    .pointer_mut("/body/breakpoints")
                    .and_then(Value::as_array_mut)
                {
                    for bp in bps {
                        if let Some(source) = bp.get_mut("source").and_then(Value::as_object_mut) {
                            rewritten |= rewrite_dap_source_object(source, uri_map);
                        }
                    }
                }
            }
            Some("locations") => {
                if let Some(source) = msg.pointer_mut("/body/source").and_then(Value::as_object_mut)
                {
                    rewritten |= rewrite_dap_source_object(source, uri_map);
                }
            }
            Some("loadedSources") => {
                if let Some(sources) = msg
                    .pointer_mut("/body/sources")
                    .and_then(Value::as_array_mut)
                {
                    for source in sources.iter_mut().filter_map(Value::as_object_mut) {
                        rewritten |= rewrite_dap_source_object(source, uri_map);
                    }
                }
            }
            _ => {}
        },
        "event" => match msg.get("event").and_then(Value::as_str) {
            Some("breakpoint") => {
                if let Some(source) = msg
                    .pointer_mut("/body/breakpoint/source")
                    .and_then(Value::as_object_mut)
                {
                    rewritten |= rewrite_dap_source_object(source, uri_map);
                }
            }
            Some("output" | "loadedSource") => {
                if let Some(source) = msg.pointer_mut("/body/source").and_then(Value::as_object_mut)
                {
                    rewritten |= rewrite_dap_source_object(source, uri_map);
                }
            }
            _ => {}
        },
        _ => {}
    }

    rewritten.then_some(msg)
}

fn file_uri_to_local_path(raw: &str) -> Option<String> {
    let rest = raw
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file://"))
        .map(|_| &raw[7..])?;
    let normalized = if let Some(after_host) = rest
        .get(..9)
        .filter(|prefix| prefix.eq_ignore_ascii_case("localhost"))
        .map(|_| &rest[9..])
        .filter(|tail| tail.starts_with('/'))
    {
        format!("file://{after_host}")
    } else {
        format!("file://{rest}")
    };
    let path = file_uri_to_path(&normalized)?;
    Some(path.to_string_lossy().into_owned())
}

fn rewrite_dap_source_object(
    source: &mut serde_json::Map<String, Value>,
    uri_map: &UriMap,
) -> bool {
    let Some(path) = source.get("path").and_then(Value::as_str).map(str::to_owned) else {
        return false;
    };
    if let Some(local_path) = file_uri_to_local_path(&path) {
        source.insert("path".to_string(), Value::String(local_path));
        return true;
    }
    if let SyncResolve::Resolved(file_uri) = resolve_uri_sync(&path, uri_map) {
        if let Some(local_path) = file_uri_to_path(&file_uri) {
            source.insert(
                "path".to_string(),
                Value::String(local_path.to_string_lossy().into_owned()),
            );
            source.remove("sourceReference");
            return true;
        }
    }
    false
}

fn contains_subslice_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn strip_kotlin_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut block_depth = 0usize;
    let mut in_line_comment = false;
    let mut in_raw_string = false;
    let mut in_string = false;
    let mut in_char = false;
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
                if block_depth == 0 {
                    out.push(' ');
                }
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
                // Trailing extra quotes belong to the raw string body until the final """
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
        if in_char {
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_char = false;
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
            } else if ch == '\'' {
                in_char = true;
            }
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_top_level_decl_start(trimmed: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "import",
        "fun",
        "class",
        "interface",
        "object",
        "enum",
        "sealed",
        "data",
        "value",
        "typealias",
        "val",
        "var",
        "abstract",
        "open",
        "internal",
        "private",
        "public",
        "protected",
        "inline",
        "expect",
        "actual",
        "suspend",
        "const",
        "external",
        "annotation",
    ];
    KEYWORDS.iter().any(|kw| {
        trimmed.strip_prefix(kw).is_some_and(|rest| {
            rest.is_empty()
                || rest.starts_with(|c: char| c.is_whitespace() || c == '<' || c == '(')
        })
    })
}

fn update_raw_string_state(line: &str, mut in_raw_string: bool) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_raw_string {
            if i + 2 < bytes.len()
                && bytes[i] == b'"'
                && bytes[i + 1] == b'"'
                && bytes[i + 2] == b'"'
            {
                if i + 3 < bytes.len() && bytes[i + 3] == b'"' {
                    i += 1;
                } else {
                    in_raw_string = false;
                    i += 3;
                }
            } else {
                i += 1;
            }
        } else if in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
        } else if i + 2 < bytes.len()
            && bytes[i] == b'"'
            && bytes[i + 1] == b'"'
            && bytes[i + 2] == b'"'
        {
            in_raw_string = true;
            i += 3;
        } else if bytes[i] == b'"' {
            in_string = true;
            i += 1;
        } else {
            i += 1;
        }
    }
    in_raw_string
}

fn extract_package_name(clean_source: &str) -> Option<String> {
    let mut in_raw_string = false;
    for line in clean_source.lines() {
        if !in_raw_string {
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
            } else if is_top_level_decl_start(trimmed) {
                break;
            }
        }
        in_raw_string = update_raw_string_state(line, in_raw_string);
    }
    None
}

fn parse_jvm_name_arg(after_ann: &str) -> Option<String> {
    let after_open = after_ann.trim_start().strip_prefix('(')?.trim_start();
    let after_named = if let Some(rest) = after_open.strip_prefix("name") {
        let rest_ws = rest.trim_start();
        if let Some(after_eq) = rest_ws.strip_prefix('=') {
            after_eq.trim_start()
        } else {
            after_open
        }
    } else {
        after_open
    };
    let after_quote = after_named.strip_prefix('"')?;
    let end_quote = after_quote.find('"')?;
    let name = after_quote[..end_quote].trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

fn extract_jvm_name_from_bracket_list(list: &str) -> Option<String> {
    let bytes = list.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        if in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        let prev_boundary = i == 0
            || !list[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.');
        if prev_boundary {
            let slice = &list[i..];
            if let Some(after_ann) = slice
                .strip_prefix("kotlin.jvm.JvmName")
                .or_else(|| slice.strip_prefix("JvmName"))
            {
                if let Some(name) = parse_jvm_name_arg(after_ann) {
                    return Some(name);
                }
            }
        }
        i += 1;
    }
    None
}

fn find_matching_bracket(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' => depth += 1,
            b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn extract_file_jvm_name(clean_source: &str) -> Option<String> {
    let mut preamble_end = clean_source.len();
    let mut offset = 0usize;
    let mut in_raw_string = false;
    for line in clean_source.split_inclusive('\n') {
        if !in_raw_string {
            let trimmed = line.trim();
            if trimmed.starts_with("package ")
                || trimmed.starts_with("package\t")
                || is_top_level_decl_start(trimmed)
            {
                preamble_end = offset;
                break;
            }
        }
        in_raw_string = update_raw_string_state(line, in_raw_string);
        offset += line.len();
    }

    let preamble = &clean_source[..preamble_end];
    let mut search_from = 0usize;
    while let Some(rel_idx) = preamble[search_from..].find("@file:") {
        let after_start = search_from + rel_idx + "@file:".len();
        let after_file = preamble[after_start..].trim_start();
        if let Some(inside_open) = after_file.strip_prefix('[') {
            if let Some(end_bracket) = find_matching_bracket(inside_open) {
                if let Some(name) = extract_jvm_name_from_bracket_list(&inside_open[..end_bracket])
                {
                    return Some(name);
                }
            }
        } else if let Some(after_ann) = after_file
            .strip_prefix("kotlin.jvm.JvmName")
            .or_else(|| after_file.strip_prefix("JvmName"))
        {
            if let Some(name) = parse_jvm_name_arg(after_ann) {
                return Some(name);
            }
        }
        search_from = after_start;
    }
    None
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

    let mut sanitized = String::with_capacity(stem.len() + 3);
    let mut chars = stem.chars();
    if let Some(first) = chars.next() {
        if first.is_numeric() {
            sanitized.push('_');
            sanitized.push(first);
        } else if first.is_alphabetic() || first == '_' || first == '$' {
            for up in first.to_uppercase() {
                sanitized.push(up);
            }
        } else {
            sanitized.push('_');
        }
    }
    for ch in chars {
        if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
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

        // Already-shutdown relay exits promptly and closes its listener
        shutdown.store(true, Ordering::Release);
        let dead_port =
            spawn_one_shot_relay(server_port, map.clone(), shutdown, Duration::from_secs(5))
                .unwrap();
        thread::sleep(Duration::from_millis(120));
        assert!(TcpStream::connect(("127.0.0.1", dead_port)).is_err());

        // Short accept_timeout closes its listener when no client connects
        let timeout_shutdown = Arc::new(AtomicBool::new(false));
        let timed_out_port = spawn_one_shot_relay(
            server_port,
            map,
            timeout_shutdown,
            Duration::from_millis(60),
        )
        .unwrap();
        thread::sleep(Duration::from_millis(180));
        assert!(TcpStream::connect(("127.0.0.1", timed_out_port)).is_err());

        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_launch_missing_main_class_from_file_and_handles_edge_cases() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-launch-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        let kt_file = root.join("1app.kt");
        std::fs::write(
            &kt_file,
            "@file:Suppress(\"unused\")\n@file:JvmName(\"CustomMain\")\npackage com.example\nval raw = \"\"\"\npackage fake.pkg\n\"\"\"\nfun main() {}\n",
        )
        .unwrap();

        let launch_raw = encode_lsp(&json!({
            "seq": 2,
            "type": "request",
            "command": "launch",
            "arguments": {"file": kt_file.to_string_lossy(), "args": ["--hi"]}
        }));
        let rewritten = rewrite_dap_client_message(launch_raw.as_bytes(), &map).unwrap();
        assert_eq!(rewritten["arguments"]["mainClass"], "com.example.CustomMain");
        assert_eq!(rewritten["arguments"]["args"], json!(["--hi"]));

        // Relative file resolved against cwd
        let plain_file = root.join("1plain.kt");
        std::fs::write(&plain_file, "fun main() {}\n").unwrap();
        let rel_launch = encode_lsp(&json!({
            "seq": 3,
            "type": "request",
            "command": "launch",
            "arguments": {"file": "1plain.kt", "cwd": root.to_string_lossy()}
        }));
        let rel_rewritten = rewrite_dap_client_message(rel_launch.as_bytes(), &map).unwrap();
        assert_eq!(rel_rewritten["arguments"]["mainClass"], "_1plainKt");

        // Explicit mainClass stays untouched (returns None)
        let explicit_launch = encode_lsp(&json!({
            "seq": 4,
            "type": "request",
            "command": "launch",
            "arguments": {"file": kt_file.to_string_lossy(), "mainClass": "com.other.Explicit"}
        }));
        assert!(rewrite_dap_client_message(explicit_launch.as_bytes(), &map).is_none());

        // Bracketed @file:[...] and raw string before/after
        assert_eq!(
            derive_kotlin_main_class(
                "/w/Main.kt",
                "@file:[Suppress(\"unused\") JvmName(\"Bracketed\")]\npackage p\nfun main() {}"
            )
            .as_deref(),
            Some("p.Bracketed")
        );
        assert_eq!(
            derive_kotlin_main_class(
                "/w/Main.kt",
                "val s = \"\"\"\npackage fake.pkg\n@file:JvmName(\"Fake\")\n\"\"\"\nfun main() {}"
            )
            .as_deref(),
            Some("MainKt")
        );

        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_jrt_and_zip_stack_traces_and_jrt_breakpoints_and_preserves_half_close_reply() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-jrt-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        // Register a cached decompiled jrt:// URI and verify setBreakpoints reverse-maps it
        let jrt_uri = "jrt:///Library/Java/Home!/java.base/java/lang/String.class";
        let cached_jrt = map
            .register_decompiled(jrt_uri, "package java.lang; class String {}", Some("java"))
            .unwrap();
        let cached_jrt_path = file_uri_to_path(&cached_jrt)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let bp_jrt = encode_lsp(&json!({
            "seq": 5,
            "type": "request",
            "command": "setBreakpoints",
            "arguments": {"source": {"path": cached_jrt_path}, "breakpoints": [{"line": 1}]}
        }));
        let bp_rewritten = rewrite_dap_client_message(bp_jrt.as_bytes(), &map).unwrap();
        assert_eq!(bp_rewritten["arguments"]["source"]["path"], jrt_uri);

        // Create a .zip source archive and verify stackTrace resolves .zip!/
        let zip_path = root.join("src.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut w = zip::ZipWriter::new(file);
            w.start_file("java.base/java/lang/Object.java", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"package java.lang; public class Object {}")
                .unwrap();
            w.finish().unwrap();
        }
        let zip_uri = format!(
            "jar://{}!/java.base/java/lang/Object.java",
            zip_path.to_string_lossy()
        );
        let st_zip = encode_lsp(&json!({
            "seq": 6,
            "request_seq": 6,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [
                    {"id": 1, "name": "Object.<init>", "source": {"path": zip_uri, "sourceReference": 11}},
                    {"id": 2, "name": "String.<init>", "source": {"path": jrt_uri, "sourceReference": 12}}
                ]
            }
        }));
        let st_rewritten = rewrite_dap_server_message(st_zip.as_bytes(), &map).unwrap();
        let frame0_path = st_rewritten["body"]["stackFrames"][0]["source"]["path"]
            .as_str()
            .unwrap();
        assert!(Path::new(frame0_path).is_file());
        assert!(st_rewritten["body"]["stackFrames"][0]["source"]
            .get("sourceReference")
            .is_none());
        // Already-cached jrt:// also resolves synchronously via uri_map
        let frame1_path = st_rewritten["body"]["stackFrames"][1]["source"]["path"]
            .as_str()
            .unwrap();
        assert!(Path::new(frame1_path).is_file());

        // Half-close: client sends disconnect + shuts down write side, still receives server reply
        let mock_server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let server_port = mock_server.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let (mut sock, _) = mock_server.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = LspReader::new(BufReader::new(sock.try_clone().unwrap()));
            let raw = reader.read_message().unwrap().unwrap();
            let req = parse_lsp_content(&raw).unwrap();
            assert_eq!(req["command"], "disconnect");
            // Wait for client's clean EOF before replying
            assert!(reader.read_message().unwrap().is_none());
            let resp = encode_lsp(&json!({
                "seq": 9,
                "request_seq": 7,
                "type": "response",
                "success": true,
                "command": "disconnect"
            }));
            write_raw(&mut sock, resp.as_bytes()).unwrap();
        });

        let shutdown = Arc::new(AtomicBool::new(false));
        let relay_port =
            spawn_one_shot_relay(server_port, map, shutdown, Duration::from_secs(5)).unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", relay_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let disc = encode_lsp(&json!({
            "seq": 7,
            "type": "request",
            "command": "disconnect"
        }));
        write_raw(&mut client, disc.as_bytes()).unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let mut client_reader = LspReader::new(BufReader::new(client));
        let reply = parse_lsp_content(&client_reader.read_message().unwrap().unwrap()).unwrap();
        assert_eq!(reply["command"], "disconnect");
        assert_eq!(reply["success"], true);

        srv.join().unwrap();
        cleanup_dir(&root);
    }

    #[test]
    fn rewrites_file_uris_in_stack_trace_breakpoints_scopes_and_events_but_not_variables() {
        let root = std::env::temp_dir().join(format!("kotlin-dap-fileuri-{}", std::process::id()));
        cleanup_dir(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        // stackTrace with file:// URI (with percent-encoded space) and file://localhost/
        let st_raw = encode_lsp(&json!({
            "seq": 10,
            "request_seq": 2,
            "type": "response",
            "success": true,
            "command": "stackTrace",
            "body": {
                "stackFrames": [
                    {
                        "id": 7,
                        "name": "main",
                        "line": 12,
                        "source": {"name": "Main.kt", "path": "file:///Users/dev/my%20proj/Main.kt"}
                    },
                    {
                        "id": 8,
                        "name": "helper",
                        "line": 20,
                        "source": {"name": "Helper.kt", "path": "file://localhost/Users/dev/Helper.kt"}
                    }
                ]
            }
        }));
        let st = rewrite_dap_server_message(st_raw.as_bytes(), &map).unwrap();
        assert_eq!(
            st["body"]["stackFrames"][0]["source"]["path"],
            "/Users/dev/my proj/Main.kt"
        );
        assert_eq!(
            st["body"]["stackFrames"][1]["source"]["path"],
            "/Users/dev/Helper.kt"
        );

        // breakpoint event
        let bp_evt_raw = encode_lsp(&json!({
            "seq": 11,
            "type": "event",
            "event": "breakpoint",
            "body": {
                "reason": "changed",
                "breakpoint": {
                    "id": 1,
                    "verified": true,
                    "source": {"name": "Main.kt", "path": "file:///Users/dev/Main.kt"}
                }
            }
        }));
        let bp_evt = rewrite_dap_server_message(bp_evt_raw.as_bytes(), &map).unwrap();
        assert_eq!(
            bp_evt["body"]["breakpoint"]["source"]["path"],
            "/Users/dev/Main.kt"
        );

        // scopes response
        let scopes_raw = encode_lsp(&json!({
            "seq": 12,
            "request_seq": 3,
            "type": "response",
            "success": true,
            "command": "scopes",
            "body": {
                "scopes": [
                    {"name": "Locals", "variablesReference": 1, "source": {"path": "file:///Users/dev/Main.kt"}}
                ]
            }
        }));
        let scopes = rewrite_dap_server_message(scopes_raw.as_bytes(), &map).unwrap();
        assert_eq!(scopes["body"]["scopes"][0]["source"]["path"], "/Users/dev/Main.kt");

        // variables response whose value happens to contain "file://..." must NOT be rewritten
        let vars_raw = encode_lsp(&json!({
            "seq": 13,
            "request_seq": 4,
            "type": "response",
            "success": true,
            "command": "variables",
            "body": {
                "variables": [
                    {"name": "url", "value": "\"file:///Users/dev/Main.kt\"", "variablesReference": 0}
                ]
            }
        }));
        assert!(rewrite_dap_server_message(vars_raw.as_bytes(), &map).is_none());

        cleanup_dir(&root);
    }
}

//! Bidirectional LSP message URI rewriting and cached-document notification routing.

#![allow(dead_code)]

use serde_json::Value;
use std::collections::{HashMap, HashSet};

use crate::uri_map::{percent_decode, UriMap};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncResolve {
    Unchanged,
    Resolved(String),
    NeedsDecompile,
}

pub fn resolve_uri_sync(uri: &str, uri_map: &UriMap) -> SyncResolve {
    if is_jrt_uri(uri) {
        return match uri_map.lookup_cached_decompiled(uri) {
            Some(cached) => SyncResolve::Resolved(cached),
            None => SyncResolve::NeedsDecompile,
        };
    }

    let Some((archive_uri, inner_raw)) = split_archive_uri(uri) else {
        return SyncResolve::Unchanged;
    };
    let archive_path = uri_to_path(archive_uri);
    let inner = percent_decode(inner_raw.trim_start_matches('/'));

    if is_binary_archive_entry(&inner) {
        return match uri_map.lookup_cached_decompiled(uri) {
            Some(cached) => SyncResolve::Resolved(cached),
            None => SyncResolve::NeedsDecompile,
        };
    }

    if let Some(file_uri) = uri_map.extract_and_register(uri, &archive_path, &inner) {
        return SyncResolve::Resolved(file_uri);
    }

    match uri_map.lookup_cached_decompiled(uri) {
        Some(cached) => SyncResolve::Resolved(cached),
        None => SyncResolve::NeedsDecompile,
    }
}

pub fn collect_decompile_uris(
    msg: &Value,
    kind: ResponseRewriteKind,
    uri_map: &UriMap,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut visit = |uri: &str| {
        if seen.insert(uri.to_string())
            && resolve_uri_sync(uri, uri_map) == SyncResolve::NeedsDecompile
        {
            out.push(uri.to_string());
        }
    };

    match kind {
        ResponseRewriteKind::Locations => {
            let items: Vec<&Value> = match msg.get("result") {
                Some(Value::Array(arr)) => arr.iter().collect(),
                Some(obj @ Value::Object(_)) => vec![obj],
                _ => Vec::new(),
            };
            for loc in items {
                for key in ["uri", "targetUri"] {
                    if let Some(u) = loc.get(key).and_then(Value::as_str) {
                        visit(u);
                    }
                }
            }
        }
        ResponseRewriteKind::WorkspaceSymbols => {
            if let Some(Value::Array(arr)) = msg.get("result") {
                for sym in arr {
                    if let Some(u) = sym.pointer("/location/uri").and_then(Value::as_str) {
                        visit(u);
                    }
                }
            }
        }
        ResponseRewriteKind::HierarchyItems => {
            if let Some(Value::Array(arr)) = msg.get("result") {
                for item in arr {
                    if let Some(u) = item.get("uri").and_then(Value::as_str) {
                        visit(u);
                    }
                }
            }
        }
        ResponseRewriteKind::IncomingCalls => {
            if let Some(Value::Array(arr)) = msg.get("result") {
                for call in arr {
                    if let Some(u) = call.pointer("/from/uri").and_then(Value::as_str) {
                        visit(u);
                    }
                }
            }
        }
        ResponseRewriteKind::OutgoingCalls => {
            if let Some(Value::Array(arr)) = msg.get("result") {
                for call in arr {
                    if let Some(u) = call.pointer("/to/uri").and_then(Value::as_str) {
                        visit(u);
                    }
                }
            }
        }
        ResponseRewriteKind::InlayHintResolve => {
            if let Some(Value::Array(parts)) = msg.pointer("/result/label") {
                for part in parts {
                    if let Some(u) = part.pointer("/location/uri").and_then(Value::as_str) {
                        visit(u);
                    }
                }
            }
        }
        ResponseRewriteKind::CodeActions => {}
    }

    out
}

pub fn rewrite_response_with_extra(
    msg: &mut Value,
    kind: ResponseRewriteKind,
    uri_map: &UriMap,
    extra: &HashMap<String, String>,
) -> bool {
    match kind {
        ResponseRewriteKind::Locations => {
            let results = match msg.get_mut("result") {
                Some(Value::Array(arr)) => arr.iter_mut().collect::<Vec<_>>(),
                Some(obj @ Value::Object(_)) => vec![obj],
                _ => return false,
            };
            let mut rewritten = false;
            for loc in results {
                for key in ["uri", "targetUri"] {
                    if rewrite_object_uri_field(loc, key, uri_map, extra) {
                        rewritten = true;
                    }
                }
            }
            rewritten
        }
        ResponseRewriteKind::WorkspaceSymbols => {
            let Some(Value::Array(arr)) = msg.get_mut("result") else {
                return false;
            };
            let mut rewritten = false;
            for sym in arr {
                if let Some(loc) = sym.get_mut("location") {
                    if rewrite_object_uri_field(loc, "uri", uri_map, extra) {
                        rewritten = true;
                    }
                }
            }
            rewritten
        }
        ResponseRewriteKind::HierarchyItems => {
            let Some(Value::Array(arr)) = msg.get_mut("result") else {
                return false;
            };
            let mut rewritten = false;
            for item in arr {
                if rewrite_object_uri_field(item, "uri", uri_map, extra) {
                    rewritten = true;
                }
            }
            rewritten
        }
        ResponseRewriteKind::IncomingCalls => {
            let Some(Value::Array(arr)) = msg.get_mut("result") else {
                return false;
            };
            let mut rewritten = false;
            for call in arr {
                if let Some(from) = call.get_mut("from") {
                    if rewrite_object_uri_field(from, "uri", uri_map, extra) {
                        rewritten = true;
                    }
                }
            }
            rewritten
        }
        ResponseRewriteKind::OutgoingCalls => {
            let Some(Value::Array(arr)) = msg.get_mut("result") else {
                return false;
            };
            let mut rewritten = false;
            for call in arr {
                if let Some(to) = call.get_mut("to") {
                    if rewrite_object_uri_field(to, "uri", uri_map, extra) {
                        rewritten = true;
                    }
                }
            }
            rewritten
        }
        ResponseRewriteKind::InlayHintResolve => {
            let Some(Value::Array(parts)) = msg.pointer_mut("/result/label") else {
                return false;
            };
            let mut rewritten = false;
            for part in parts {
                if let Some(loc) = part.get_mut("location") {
                    if rewrite_object_uri_field(loc, "uri", uri_map, extra) {
                        rewritten = true;
                    }
                }
            }
            rewritten
        }
        ResponseRewriteKind::CodeActions => false,
    }
}

pub fn parse_decompile_result(msg: &Value) -> Option<(String, Option<String>)> {
    if msg.get("error").is_some() {
        return None;
    }
    let result = msg.get("result")?;
    if let Some(code) = result.as_str() {
        return Some((code.to_string(), None));
    }
    let code = result.get("code").and_then(Value::as_str)?;
    let language = result
        .get("language")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((code.to_string(), language))
}

fn is_jrt_uri(uri: &str) -> bool {
    uri.as_bytes()
        .get(..4)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"jrt:"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseRewriteKind {
    Locations,
    WorkspaceSymbols,
    HierarchyItems,
    IncomingCalls,
    OutgoingCalls,
    InlayHintResolve,
    CodeActions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedDocMode {
    RewriteToArchive,
    Suppress,
}

#[derive(Debug, PartialEq)]
pub enum NotificationAction {
    ForwardRaw,
    ForwardRewritten(Value),
    Drop,
}

pub fn response_rewrite_kind(method: &str) -> Option<ResponseRewriteKind> {
    match method {
        "textDocument/definition"
        | "textDocument/typeDefinition"
        | "textDocument/implementation"
        | "textDocument/declaration"
        | "textDocument/references" => Some(ResponseRewriteKind::Locations),
        "workspace/symbol" => Some(ResponseRewriteKind::WorkspaceSymbols),
        "textDocument/prepareCallHierarchy"
        | "textDocument/prepareTypeHierarchy"
        | "typeHierarchy/supertypes"
        | "typeHierarchy/subtypes" => Some(ResponseRewriteKind::HierarchyItems),
        "callHierarchy/incomingCalls" => Some(ResponseRewriteKind::IncomingCalls),
        "callHierarchy/outgoingCalls" => Some(ResponseRewriteKind::OutgoingCalls),
        "inlayHint/resolve" => Some(ResponseRewriteKind::InlayHintResolve),
        _ => None,
    }
}

pub fn rewrite_response(
    msg: &mut Value,
    kind: ResponseRewriteKind,
    uri_map: &UriMap,
) -> bool {
    rewrite_response_with_extra(msg, kind, uri_map, &HashMap::new())
}

fn rewrite_object_uri_field(
    obj: &mut Value,
    key: &str,
    uri_map: &UriMap,
    extra: &HashMap<String, String>,
) -> bool {
    let Some(uri) = obj.get(key).and_then(Value::as_str).map(str::to_owned) else {
        return false;
    };
    let resolved = if let Some(u) = extra.get(&uri) {
        Some(u.clone())
    } else {
        match resolve_uri_sync(&uri, uri_map) {
            SyncResolve::Resolved(u) => Some(u),
            SyncResolve::Unchanged | SyncResolve::NeedsDecompile => None,
        }
    };
    let Some(new_uri) = resolved else {
        return false;
    };
    if let Some(slot) = obj.get_mut(key) {
        *slot = Value::String(new_uri);
        return true;
    }
    false
}

pub fn rewrite_request_uris(msg: &mut Value, uri_map: &UriMap) -> bool {
    let mut rewritten = false;
    for pointer in ["/params/textDocument/uri", "/params/item/uri"] {
        let Some(current) = msg.pointer(pointer).and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if let Some(original_uri) = uri_map.lookup_original_uri(&current) {
            if let Some(slot) = msg.pointer_mut(pointer) {
                *slot = Value::String(original_uri);
                rewritten = true;
            }
        }
    }
    rewritten
}

pub fn route_notification(
    msg: &Value,
    uri_map: &UriMap,
    mode: CachedDocMode,
) -> NotificationAction {
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return NotificationAction::ForwardRaw;
    };
    let Some(uri) = msg.pointer("/params/textDocument/uri").and_then(Value::as_str) else {
        return NotificationAction::ForwardRaw;
    };
    if !uri_map.is_cached_file_uri(uri) {
        return NotificationAction::ForwardRaw;
    }

    match method {
        "textDocument/didChange" | "textDocument/didSave" => NotificationAction::Drop,
        "textDocument/didOpen" | "textDocument/didClose" => match mode {
            CachedDocMode::Suppress => NotificationAction::Drop,
            CachedDocMode::RewriteToArchive => {
                let Some(original_uri) = uri_map.lookup_original_uri(uri) else {
                    return NotificationAction::Drop;
                };
                let mut cloned = msg.clone();
                if let Some(slot) = cloned.pointer_mut("/params/textDocument/uri") {
                    *slot = Value::String(original_uri);
                    NotificationAction::ForwardRewritten(cloned)
                } else {
                    NotificationAction::Drop
                }
            }
        },
        _ => NotificationAction::ForwardRaw,
    }
}

fn is_binary_archive_entry(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    lower.ends_with(".class")
        || lower.ends_with(".kotlin_builtins")
        || lower.ends_with(".kotlin_metadata")
        || lower.ends_with(".knm")
}

/// Split `…/foo.jar!/inner/File.kt` into (`…/foo.jar` with its scheme, `inner/File.kt`).
/// Matches both `.jar!/` and `.zip!/` case-insensitively.
pub fn split_archive_uri(uri: &str) -> Option<(&str, &str)> {
    let lower = uri.to_ascii_lowercase();
    let sep = [".jar!/", ".zip!/"]
        .iter()
        .filter_map(|marker| lower.find(marker).map(|i| i + 4))
        .min()?;

    let archive = &uri[..sep];
    let inner = uri[sep..].strip_prefix("!/")?;
    Some((archive, inner))
}

/// Turn an archive URI (`jar:///...`, `file:///...`, `jar:file:/...`, `jar://file:///...`)
/// into a local filesystem path.
pub fn uri_to_path(archive_uri: &str) -> String {
    let mut s = archive_uri;
    // Strip optional outer archive scheme (`jar://`, `jar:`, `zip://`, `zip:`)
    for prefix in ["jar://", "zip://", "jar:", "zip:"] {
        if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
            s = &s[prefix.len()..];
            break;
        }
    }
    // Strip optional `file://`, `file:` (single-slash Java URL), or any generic `<scheme>://`
    if s.len() >= 7 && s[..7].eq_ignore_ascii_case("file://") {
        s = &s[7..];
    } else if s.len() >= 5 && s[..5].eq_ignore_ascii_case("file:") {
        s = &s[5..];
    } else if let Some((_, rest)) = s.split_once("://") {
        s = rest;
    }

    let decoded = percent_decode(s);

    #[cfg(windows)]
    {
        return decoded
            .strip_prefix('/')
            .filter(|p| p.as_bytes().get(1) == Some(&b':'))
            .map(str::to_owned)
            .unwrap_or(decoded);
    }
    #[cfg(not(windows))]
    {
        decoded
    }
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
        w.write_all(b"public expect class Boolean").unwrap();
        w.start_file("kotlin/Binary.class", SimpleFileOptions::default())
            .unwrap();
        w.write_all(&[0xCA, 0xFE, 0xBA, 0xBE]).unwrap();
        w.start_file("kotlin/kotlin.kotlin_builtins", SimpleFileOptions::default())
            .unwrap();
        w.write_all(&[0x08, 0x01, 0x12, 0xDD, 0xFF]).unwrap();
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
    fn splits_jar_zip_and_ignores_plain_files() {
        assert_eq!(
            split_archive_uri("jar:///opt/jdk/lib/src.zip!/java.base/java/time/Instant.java"),
            Some(("jar:///opt/jdk/lib/src.zip", "java.base/java/time/Instant.java"))
        );
        assert_eq!(
            split_archive_uri("file:///Users/Jane%20Doe/lib-sources.jar!/pkg/My%20File.kt"),
            Some(("file:///Users/Jane%20Doe/lib-sources.jar", "pkg/My%20File.kt"))
        );
        assert_eq!(split_archive_uri("file:///home/u/project/Main.kt"), None);
        assert_eq!(
            uri_to_path("jar:///Users/Jane%20Doe/lib-sources.jar"),
            "/Users/Jane Doe/lib-sources.jar"
        );
        assert_eq!(
            uri_to_path("jar:file:/Users/Jane%20Doe/lib-sources.jar"),
            "/Users/Jane Doe/lib-sources.jar"
        );
        assert_eq!(
            uri_to_path("jar://file:///Users/Jane%20Doe/lib-sources.jar"),
            "/Users/Jane Doe/lib-sources.jar"
        );
    }

    #[test]
    fn classifies_all_supported_location_methods() {
        assert_eq!(
            response_rewrite_kind("textDocument/definition"),
            Some(ResponseRewriteKind::Locations)
        );
        assert_eq!(
            response_rewrite_kind("textDocument/references"),
            Some(ResponseRewriteKind::Locations)
        );
        assert_eq!(
            response_rewrite_kind("workspace/symbol"),
            Some(ResponseRewriteKind::WorkspaceSymbols)
        );
        assert_eq!(
            response_rewrite_kind("textDocument/prepareCallHierarchy"),
            Some(ResponseRewriteKind::HierarchyItems)
        );
        assert_eq!(
            response_rewrite_kind("callHierarchy/incomingCalls"),
            Some(ResponseRewriteKind::IncomingCalls)
        );
        assert_eq!(
            response_rewrite_kind("callHierarchy/outgoingCalls"),
            Some(ResponseRewriteKind::OutgoingCalls)
        );
        assert_eq!(
            response_rewrite_kind("typeHierarchy/supertypes"),
            Some(ResponseRewriteKind::HierarchyItems)
        );
        assert_eq!(
            response_rewrite_kind("inlayHint/resolve"),
            Some(ResponseRewriteKind::InlayHintResolve)
        );
        assert_eq!(response_rewrite_kind("textDocument/inlayHint"), None);
        assert_eq!(response_rewrite_kind("textDocument/hover"), None);
    }

    #[test]
    fn rewrites_locations_location_links_workspace_symbols_and_hierarchy() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-resolve-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let jar_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());

        // LocationLink[]
        let mut def = json!({"jsonrpc":"2.0","id":1,"result":[{"targetUri": jar_uri}]});
        assert!(rewrite_response(&mut def, ResponseRewriteKind::Locations, &map));
        let cached = def["result"][0]["targetUri"].as_str().unwrap().to_string();
        assert!(cached.starts_with("file://"));

        // workspace/symbol
        let mut sym =
            json!({"jsonrpc":"2.0","id":2,"result":[{"name":"Boolean","location":{"uri": jar_uri}}]});
        assert!(rewrite_response(
            &mut sym,
            ResponseRewriteKind::WorkspaceSymbols,
            &map
        ));
        assert_eq!(sym["result"][0]["location"]["uri"], cached);

        // callHierarchy/incomingCalls + outgoingCalls
        let mut inc = json!({"jsonrpc":"2.0","id":3,"result":[{"from":{"uri": jar_uri}}]});
        assert!(rewrite_response(
            &mut inc,
            ResponseRewriteKind::IncomingCalls,
            &map
        ));
        assert_eq!(inc["result"][0]["from"]["uri"], cached);

        let mut out = json!({"jsonrpc":"2.0","id":4,"result":[{"to":{"uri": jar_uri}}]});
        assert!(rewrite_response(
            &mut out,
            ResponseRewriteKind::OutgoingCalls,
            &map
        ));
        assert_eq!(out["result"][0]["to"]["uri"], cached);

        // Reverse rewrite: hover & callHierarchy/incomingCalls
        let mut hover = json!({"jsonrpc":"2.0","id":5,"method":"textDocument/hover","params":{"textDocument":{"uri": cached}}});
        assert!(rewrite_request_uris(&mut hover, &map));
        assert_eq!(hover["params"]["textDocument"]["uri"], jar_uri);

        let mut call_req = json!({"jsonrpc":"2.0","id":6,"method":"callHierarchy/incomingCalls","params":{"item":{"uri": cached}}});
        assert!(rewrite_request_uris(&mut call_req, &map));
        assert_eq!(call_req["params"]["item"]["uri"], jar_uri);

        cleanup_dir(&root);
    }

    #[test]
    fn skips_binary_class_and_kotlin_metadata_entries_without_extracting() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-class-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        for entry in ["kotlin/Binary.class", "kotlin/kotlin.kotlin_builtins"] {
            let bin_uri = format!("jar://{}!/{entry}", jar.to_string_lossy());
            let mut resp = json!({"jsonrpc":"2.0","id":1,"result":{"uri": bin_uri}});
            assert!(!rewrite_response(&mut resp, ResponseRewriteKind::Locations, &map));
            assert_eq!(resp["result"]["uri"], bin_uri);
        }
        cleanup_dir(&root);
    }

    #[test]
    fn routes_cached_document_notifications_safely() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-notif-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let jar_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let cached = map
            .extract_and_register(&jar_uri, &jar.to_string_lossy(), "kotlin/Boolean.kt")
            .unwrap();

        let did_change = json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{"textDocument":{"uri": cached}}});
        assert_eq!(
            route_notification(&did_change, &map, CachedDocMode::RewriteToArchive),
            NotificationAction::Drop
        );
        assert_eq!(
            route_notification(&did_change, &map, CachedDocMode::Suppress),
            NotificationAction::Drop
        );

        let did_open = json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri": cached,"text":"val x = \"\\\"id\\\": 1\""}}});
        assert_eq!(
            route_notification(&did_open, &map, CachedDocMode::Suppress),
            NotificationAction::Drop
        );
        match route_notification(&did_open, &map, CachedDocMode::RewriteToArchive) {
            NotificationAction::ForwardRewritten(v) => {
                assert_eq!(v["params"]["textDocument"]["uri"], jar_uri)
            }
            other => panic!("expected ForwardRewritten, got {other:?}"),
        }

        let workspace_open = json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///project/Main.kt"}}});
        assert_eq!(
            route_notification(&workspace_open, &map, CachedDocMode::Suppress),
            NotificationAction::ForwardRaw
        );

        cleanup_dir(&root);
    }

    #[test]
    fn classifies_sync_vs_needs_decompile_and_deduplicates_targets() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-sync-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        let src_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let cls_uri = format!("jar://{}!/kotlin/Binary.class", jar.to_string_lossy());
        let jrt_uri = "jrt:///opt/jdk!/java.base/java/lang/String.class";

        assert_eq!(
            resolve_uri_sync("file:///workspace/Main.kt", &map),
            SyncResolve::Unchanged
        );
        // Non-ASCII / multi-byte UTF-8 URIs straddling byte index 4 must not panic
        assert_eq!(
            resolve_uri_sync("a🦀b/Main.kt", &map),
            SyncResolve::Unchanged
        );
        assert_eq!(
            resolve_uri_sync("日本語.kt", &map),
            SyncResolve::Unchanged
        );
        assert!(matches!(
            resolve_uri_sync(&src_uri, &map),
            SyncResolve::Resolved(u) if u.starts_with("file://")
        ));
        assert_eq!(resolve_uri_sync(&cls_uri, &map), SyncResolve::NeedsDecompile);
        assert_eq!(resolve_uri_sync(jrt_uri, &map), SyncResolve::NeedsDecompile);

        let resp = json!({"jsonrpc":"2.0","id":1,"result":[
            {"uri": cls_uri}, {"uri": cls_uri}, {"uri": jrt_uri}, {"uri": src_uri}
        ]});
        assert_eq!(
            collect_decompile_uris(&resp, ResponseRewriteKind::Locations, &map),
            vec![cls_uri.clone(), jrt_uri.to_string()]
        );

        let cached_cls = map
            .register_decompiled(&cls_uri, "class Binary", Some("kotlin"))
            .unwrap();
        assert_eq!(
            resolve_uri_sync(&cls_uri, &map),
            SyncResolve::Resolved(cached_cls)
        );

        cleanup_dir(&root);
    }

    #[test]
    fn parses_decompile_object_bare_string_and_errors() {
        assert_eq!(
            parse_decompile_result(
                &json!({"id":"p-1","result":{"code":"class A","language":"kotlin"}})
            ),
            Some(("class A".to_string(), Some("kotlin".to_string())))
        );
        assert_eq!(
            parse_decompile_result(&json!({"id":"p-1","result":"class B"})),
            Some(("class B".to_string(), None))
        );
        assert_eq!(
            parse_decompile_result(&json!({"id":"p-1","result":null})),
            None
        );
        assert_eq!(
            parse_decompile_result(
                &json!({"id":"p-1","error":{"code":-32603,"message":"fail"}})
            ),
            None
        );
    }

    #[test]
    fn rewrites_and_collects_inlay_hint_resolve_label_part_locations() {
        let root = std::env::temp_dir().join(format!("kotlin-lsp-inlay-{}", std::process::id()));
        cleanup_dir(&root);
        std::fs::create_dir_all(&root).unwrap();
        let jar = fixture_jar(&root);
        let map = UriMap::new(root.join("kotlin-lsp-sources"));
        let src_uri = format!("jar://{}!/kotlin/Boolean.kt", jar.to_string_lossy());
        let cls_uri = format!("jar://{}!/kotlin/Binary.class", jar.to_string_lossy());

        let mut resp = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "result": {
                "position": {"line": 1, "character": 5},
                "label": [
                    {"value": ": "},
                    {"value": "Boolean", "location": {"uri": src_uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 7}}}},
                    {"value": "<Binary>", "location": {"uri": cls_uri, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 6}}}}
                ]
            }
        });

        assert_eq!(
            collect_decompile_uris(&resp, ResponseRewriteKind::InlayHintResolve, &map),
            vec![cls_uri.clone()]
        );

        let mut extra = HashMap::new();
        extra.insert(cls_uri.clone(), "file:///tmp/decompiled/Binary.kt".to_string());
        assert!(rewrite_response_with_extra(
            &mut resp,
            ResponseRewriteKind::InlayHintResolve,
            &map,
            &extra
        ));
        assert!(resp["result"]["label"][1]["location"]["uri"]
            .as_str()
            .unwrap()
            .starts_with("file://"));
        assert_eq!(
            resp["result"]["label"][2]["location"]["uri"],
            "file:///tmp/decompiled/Binary.kt"
        );
        assert_eq!(resp["result"]["label"][0]["value"], ": ");

        // Plain string label passes through untouched
        let mut plain = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "result": {"position": {"line": 1, "character": 5}, "label": ": String"}
        });
        assert!(collect_decompile_uris(
            &plain,
            ResponseRewriteKind::InlayHintResolve,
            &map
        )
        .is_empty());
        assert!(!rewrite_response(
            &mut plain,
            ResponseRewriteKind::InlayHintResolve,
            &map
        ));
        assert_eq!(plain["result"]["label"], ": String");

        // Edge cases: null result, JSON-RPC error, empty label array, null location, and duplicate URIs
        for edge in [
            json!({"jsonrpc": "2.0", "id": 12, "result": null}),
            json!({"jsonrpc": "2.0", "id": 13, "error": {"code": -32603, "message": "boom"}}),
            json!({"jsonrpc": "2.0", "id": 14, "result": {"label": []}}),
            json!({"jsonrpc": "2.0", "id": 15, "result": {"label": [{"value": "x", "location": null}]}}),
        ] {
            let mut copy = edge.clone();
            assert!(collect_decompile_uris(&copy, ResponseRewriteKind::InlayHintResolve, &map).is_empty());
            assert!(!rewrite_response(&mut copy, ResponseRewriteKind::InlayHintResolve, &map));
            assert_eq!(copy, edge);
        }

        let mut dup = json!({
            "jsonrpc": "2.0",
            "id": 16,
            "result": {
                "label": [
                    {"value": "Binary", "location": {"uri": cls_uri}},
                    {"value": "Binary", "location": {"uri": cls_uri}}
                ]
            }
        });
        assert_eq!(
            collect_decompile_uris(&dup, ResponseRewriteKind::InlayHintResolve, &map),
            vec![cls_uri.clone()]
        );
        assert!(rewrite_response_with_extra(
            &mut dup,
            ResponseRewriteKind::InlayHintResolve,
            &map,
            &extra
        ));
        assert_eq!(
            dup["result"]["label"][0]["location"]["uri"],
            "file:///tmp/decompiled/Binary.kt"
        );
        assert_eq!(
            dup["result"]["label"][1]["location"]["uri"],
            "file:///tmp/decompiled/Binary.kt"
        );

        cleanup_dir(&root);
    }
}

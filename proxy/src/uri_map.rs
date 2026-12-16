//! Deterministic archive source cache and bidirectional URI mapping.

#![allow(dead_code)]

use std::{
    collections::HashMap,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const CACHE_DIR_NAME: &str = "kotlin-lsp-sources";
const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

#[derive(Clone)]
pub struct UriMap {
    cache_dir: PathBuf,
    marker: String,
    io_lock: Arc<Mutex<()>>,
    forward: Arc<Mutex<HashMap<String, String>>>,
    reverse: Arc<Mutex<HashMap<PathBuf, String>>>,
}

impl UriMap {
    pub fn new(cache_dir: PathBuf) -> Self {
        let canonical = canonicalize_best_effort(&cache_dir);
        let marker = canonical
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(CACHE_DIR_NAME)
            .to_string();
        Self {
            cache_dir: canonical,
            marker,
            io_lock: Arc::new(Mutex::new(())),
            forward: Arc::new(Mutex::new(HashMap::new())),
            reverse: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn default_temp() -> Self {
        Self::new(env::temp_dir().join(CACHE_DIR_NAME))
    }

    pub fn cache_marker(&self) -> &str {
        &self.marker
    }

    pub fn cache_path_for(&self, archive_path: &str, inner: &str) -> PathBuf {
        let file_name = inner.rsplit('/').next().unwrap_or("Unknown");
        let (stem, ext) = file_name.rsplit_once('.').unwrap_or((file_name, "txt"));
        let hash = fnv1a_64(&[archive_path.as_bytes(), &[0u8], inner.as_bytes()]);
        let dir = canonicalize_best_effort(&self.cache_dir);
        dir.join(format!("{stem}-{hash:016x}.{ext}"))
    }

    pub fn extract_and_register(
        &self,
        original_uri: &str,
        archive_path: &str,
        inner: &str,
    ) -> Option<String> {
        let _io = self.io_lock.lock().unwrap();
        fs::create_dir_all(&self.cache_dir).ok()?;
        let out_path = self.cache_path_for(archive_path, inner);

        if !out_path.exists() {
            let content = read_zip_entry(archive_path, inner)?;
            if std::str::from_utf8(&content).is_err() {
                return None;
            }
            fs::write(&out_path, content).ok()?;
            if let Ok(meta) = fs::metadata(&out_path) {
                let mut perms = meta.permissions();
                perms.set_readonly(true);
                let _ = fs::set_permissions(&out_path, perms);
            }
        }

        let sidecar = sidecar_path(&out_path);
        if !sidecar.exists() {
            let _ = fs::write(&sidecar, original_uri.as_bytes());
        }

        let key = canonicalize_best_effort(&out_path);
        let file_uri = path_to_file_uri(&key);
        self.reverse
            .lock()
            .unwrap()
            .insert(key, original_uri.to_string());
        self.forward
            .lock()
            .unwrap()
            .insert(original_uri.to_string(), file_uri.clone());

        Some(file_uri)
    }

    pub fn lookup_original_uri(&self, file_uri: &str) -> Option<String> {
        let path = file_uri_to_path(file_uri)?;
        let canonical = canonicalize_best_effort(&path);
        let cache_root = canonicalize_best_effort(&self.cache_dir);
        if !canonical.starts_with(&cache_root) {
            return None;
        }

        if let Some(uri) = self.reverse.lock().unwrap().get(&canonical).cloned() {
            return Some(uri);
        }

        let sidecar = sidecar_path(&canonical);
        let contents = fs::read_to_string(&sidecar).ok()?;
        let uri = contents.trim().to_string();
        if uri.is_empty() {
            return None;
        }

        self.reverse.lock().unwrap().insert(canonical, uri.clone());
        Some(uri)
    }

    pub fn is_cached_file_uri(&self, file_uri: &str) -> bool {
        let Some(path) = file_uri_to_path(file_uri) else {
            return false;
        };
        let canonical = canonicalize_best_effort(&path);
        let cache_root = canonicalize_best_effort(&self.cache_dir);
        canonical.starts_with(&cache_root)
    }

    pub fn register_decompiled(
        &self,
        raw_uri: &str,
        code: &str,
        language: Option<&str>,
    ) -> Option<String> {
        let _io = self.io_lock.lock().unwrap();
        fs::create_dir_all(&self.cache_dir).ok()?;
        let (stem, hash) = decompiled_stem_and_hash(raw_uri);
        let ext = decompile_extension(raw_uri, language);
        let dir = canonicalize_best_effort(&self.cache_dir);
        let out_path = dir.join(format!("{stem}-{hash:016x}.{ext}"));

        if !out_path.exists() {
            fs::write(&out_path, code.as_bytes()).ok()?;
            if let Ok(meta) = fs::metadata(&out_path) {
                let mut perms = meta.permissions();
                perms.set_readonly(true);
                let _ = fs::set_permissions(&out_path, perms);
            }
        }

        let sidecar = sidecar_path(&out_path);
        let needs_sidecar = fs::read_to_string(&sidecar)
            .ok()
            .map(|s| s.trim() != raw_uri)
            .unwrap_or(true);
        if needs_sidecar {
            let _ = fs::write(&sidecar, raw_uri.as_bytes());
        }

        let key = canonicalize_best_effort(&out_path);
        let file_uri = path_to_file_uri(&key);
        self.reverse
            .lock()
            .unwrap()
            .insert(key, raw_uri.to_string());
        self.forward
            .lock()
            .unwrap()
            .insert(raw_uri.to_string(), file_uri.clone());
        Some(file_uri)
    }

    pub fn lookup_cached_decompiled(&self, raw_uri: &str) -> Option<String> {
        let _io = self.io_lock.lock().unwrap();
        if let Some(uri) = self.forward.lock().unwrap().get(raw_uri).cloned() {
            return Some(uri);
        }

        let (stem, hash) = decompiled_stem_and_hash(raw_uri);
        let dir = canonicalize_best_effort(&self.cache_dir);
        for ext in ["kt", "java", "txt"] {
            let candidate = dir.join(format!("{stem}-{hash:016x}.{ext}"));
            if !candidate.is_file() {
                continue;
            }
            let sidecar = sidecar_path(&candidate);
            let matches = fs::read_to_string(&sidecar)
                .ok()
                .is_some_and(|s| s.trim() == raw_uri);
            if matches {
                let key = canonicalize_best_effort(&candidate);
                let file_uri = path_to_file_uri(&key);
                self.reverse
                    .lock()
                    .unwrap()
                    .insert(key, raw_uri.to_string());
                self.forward
                    .lock()
                    .unwrap()
                    .insert(raw_uri.to_string(), file_uri.clone());
                return Some(file_uri);
            }
        }
        None
    }

    /// Clear cached extracted/decompiled source files on disk and reset the forward cache.
    /// Preserves `reverse` in-memory mappings so already-open cached library tabs retain
    /// hover/nested-definition and `didClose` routing until closed.
    pub fn clear_cache(&self) -> std::io::Result<usize> {
        let _io = self.io_lock.lock().unwrap();
        self.forward.lock().unwrap().clear();

        let entries = match fs::read_dir(&self.cache_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };

        let mut removed_sources = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            removed_sources += remove_cache_entry_best_effort(&path);
        }
        Ok(removed_sources)
    }
}

fn remove_cache_entry_best_effort(path: &Path) -> usize {
    let Ok(sym_meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if sym_meta.is_dir() {
        let mut removed = 0usize;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                removed += remove_cache_entry_best_effort(&entry.path());
            }
        }
        let _ = fs::remove_dir(path);
        return removed;
    }

    if !sym_meta.file_type().is_symlink() {
        let mut perms = sym_meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }

    if fs::remove_file(path).is_ok() {
        let is_sidecar = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".uri"));
        usize::from(!is_sidecar)
    } else {
        0
    }
}

fn decompiled_stem_and_hash(raw_uri: &str) -> (String, u64) {
    let segment = raw_uri
        .rsplit(['/', '\\', '!'])
        .find(|s| !s.is_empty())
        .unwrap_or("Decompiled");
    let decoded = percent_decode(segment);
    let raw_stem = decoded
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&decoded);
    let clean: String = raw_stem
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let stem = if clean.is_empty() {
        "Decompiled".to_string()
    } else {
        clean
    };
    let hash = fnv1a_64(&[raw_uri.as_bytes()]);
    (stem, hash)
}

fn decompile_extension(raw_uri: &str, language: Option<&str>) -> &'static str {
    if let Some(lang) = language {
        if lang.eq_ignore_ascii_case("kotlin") {
            return "kt";
        }
        if lang.eq_ignore_ascii_case("java") {
            return "java";
        }
    }
    let lower = raw_uri.to_ascii_lowercase();
    if lower.ends_with(".kotlin_builtins")
        || lower.ends_with(".kotlin_metadata")
        || lower.ends_with(".knm")
    {
        "kt"
    } else if lower.ends_with(".class") || lower.starts_with("jrt:") {
        "java"
    } else {
        "txt"
    }
}

fn fnv1a_64(chunks: &[&[u8]]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for chunk in chunks {
        for &b in *chunk {
            hash ^= b as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    hash
}

pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let raw = if let Ok(canon) = fs::canonicalize(path) {
        canon
    } else {
        let mut tail = Vec::new();
        let mut cur = path;
        let mut resolved = None;
        while let Some(parent) = cur.parent() {
            if let Some(name) = cur.file_name() {
                tail.push(name.to_os_string());
            }
            if let Ok(canon_parent) = fs::canonicalize(parent) {
                let mut result = canon_parent;
                for part in tail.into_iter().rev() {
                    result.push(part);
                }
                resolved = Some(result);
                break;
            }
            cur = parent;
        }
        resolved.unwrap_or_else(|| path.to_path_buf())
    };
    strip_windows_verbatim(&raw)
}

fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn sidecar_path(cached_path: &Path) -> PathBuf {
    let mut os = cached_path.as_os_str().to_os_string();
    os.push(".uri");
    PathBuf::from(os)
}

fn read_zip_entry(archive: &str, inner: &str) -> Option<Vec<u8>> {
    let file = fs::File::open(archive).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut entry = zip.by_name(inner).ok()?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_path(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn path_to_file_uri(path: &Path) -> String {
    let clean = strip_windows_verbatim(path);
    let normalized = clean.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode_path(&normalized);
    if let Some(unc) = encoded.strip_prefix("//") {
        format!("file://{unc}")
    } else if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("file://"))
        .map(|_| &uri[7..])?;
    let rest = if let Some(after_host) = rest
        .get(..9)
        .filter(|prefix| prefix.eq_ignore_ascii_case("localhost"))
        .map(|_| &rest[9..])
        .filter(|tail| tail.starts_with('/'))
    {
        after_host
    } else {
        rest
    };
    let decoded = percent_decode(rest);
    #[cfg(windows)]
    {
        if !decoded.starts_with('/') {
            let bytes = decoded.as_bytes();
            let is_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
            if !is_drive && !decoded.is_empty() {
                return Some(PathBuf::from(format!(r"\\{}", decoded.replace('/', r"\"))));
            }
        }
        let trimmed = decoded
            .strip_prefix('/')
            .filter(|s| s.as_bytes().get(1) == Some(&b':'))
            .unwrap_or(&decoded);
        Some(PathBuf::from(trimmed))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from(decoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn make_test_zip(dir: &Path, name: &str, entry: &str, content: &str) -> PathBuf {
        let zip_path = dir.join(name);
        let file = fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file(entry, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(content.as_bytes()).unwrap();
        writer.finish().unwrap();
        zip_path
    }

    fn cleanup_dir(dir: &Path) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    cleanup_dir(&path);
                } else if let Ok(meta) = fs::metadata(&path) {
                    let mut perms = meta.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&path, perms);
                }
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cache_path_is_deterministic_and_avoids_same_filename_collisions() {
        let dir = env::temp_dir().join("kotlin-lsp-uri-map-test-det");
        let map = UriMap::new(dir);
        let a1 = map.cache_path_for("/a/lib-1-sources.jar", "kotlin/Strings.kt");
        let a2 = map.cache_path_for("/a/lib-1-sources.jar", "kotlin/Strings.kt");
        let b = map.cache_path_for("/b/lib-2-sources.jar", "kotlin/Strings.kt");
        assert_eq!(a1, a2);
        assert_ne!(a1, b);
        assert!(a1
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("Strings-"));
        assert!(a1.extension().unwrap() == "kt");
    }

    #[test]
    fn extracts_marks_readonly_and_round_trips_memory_and_cold_sidecar() {
        let root = env::temp_dir().join(format!("kotlin-lsp-test-{}", std::process::id()));
        cleanup_dir(&root);
        fs::create_dir_all(&root).unwrap();
        let cache = root.join("kotlin-lsp-sources");
        let zip_path = make_test_zip(
            &root,
            "my lib-sources.jar",
            "pkg/My File.kt",
            "class MyFile",
        );
        let orig_uri = format!(
            "jar://{}!/pkg/My%20File.kt",
            path_to_file_uri(&zip_path).trim_start_matches("file://")
        );

        let map1 = UriMap::new(cache.clone());
        let file_uri = map1
            .extract_and_register(&orig_uri, &zip_path.to_string_lossy(), "pkg/My File.kt")
            .unwrap();
        assert!(file_uri.starts_with("file://"));
        assert!(file_uri.contains("My%20File-"));

        let extracted = file_uri_to_path(&file_uri).unwrap();
        assert_eq!(fs::read_to_string(&extracted).unwrap(), "class MyFile");
        assert!(fs::metadata(&extracted).unwrap().permissions().readonly());
        assert_eq!(
            map1.lookup_original_uri(&file_uri).as_deref(),
            Some(orig_uri.as_str())
        );
        assert!(map1.is_cached_file_uri(&file_uri));

        // Fresh UriMap simulates LSP restart with tab still open: resolves via .uri sidecar
        let map2 = UriMap::new(cache.clone());
        assert_eq!(
            map2.lookup_original_uri(&file_uri).as_deref(),
            Some(orig_uri.as_str())
        );

        cleanup_dir(&root);
    }

    #[test]
    fn heals_missing_sidecar_for_existing_readonly_file_and_handles_missing_sidecar_lookup() {
        let root = env::temp_dir().join(format!("kotlin-lsp-heal-{}", std::process::id()));
        cleanup_dir(&root);
        fs::create_dir_all(&root).unwrap();
        let cache = root.join("kotlin-lsp-sources");
        let zip_path = make_test_zip(
            &root,
            "stdlib-sources.jar",
            "kotlin/Boolean.kt",
            "class Boolean",
        );
        let orig_uri = "jar:///stdlib-sources.jar!/kotlin/Boolean.kt";

        let map = UriMap::new(cache.clone());
        let file_uri = map
            .extract_and_register(orig_uri, &zip_path.to_string_lossy(), "kotlin/Boolean.kt")
            .unwrap();
        let extracted = file_uri_to_path(&file_uri).unwrap();
        let sidecar = sidecar_path(&extracted);
        fs::remove_file(&sidecar).unwrap();

        // Lookup on fresh map without sidecar returns None cleanly (no panic)
        let cold_map = UriMap::new(cache.clone());
        assert_eq!(cold_map.lookup_original_uri(&file_uri), None);

        // Re-registering heals missing sidecar even though extracted file is read-only
        let healed_uri = cold_map
            .extract_and_register(orig_uri, &zip_path.to_string_lossy(), "kotlin/Boolean.kt")
            .unwrap();
        assert_eq!(healed_uri, file_uri);
        assert_eq!(
            UriMap::new(cache).lookup_original_uri(&file_uri).as_deref(),
            Some(orig_uri)
        );

        cleanup_dir(&root);
    }

    #[test]
    fn strips_windows_verbatim_prefix_when_building_file_uri() {
        assert_eq!(
            path_to_file_uri(Path::new(r"\\?\C:\Users\Jane Doe\Temp\kotlin-lsp-sources\Boolean-0123.kt")),
            "file:///C:/Users/Jane%20Doe/Temp/kotlin-lsp-sources/Boolean-0123.kt"
        );
        assert_eq!(
            path_to_file_uri(Path::new(r"\\?\UNC\server\share\Boolean-0123.kt")),
            "file://server/share/Boolean-0123.kt"
        );
    }

    #[test]
    fn registers_and_reloads_decompiled_kotlin_java_and_jrt_files() {
        let root = env::temp_dir().join(format!("kotlin-lsp-dec-{}", std::process::id()));
        cleanup_dir(&root);
        fs::create_dir_all(&root).unwrap();
        let cache = root.join("kotlin-lsp-sources");

        let kt_uri = "jar:///opt/kotlin/lib/util-8.jar!/kotlin/kotlin.kotlin_builtins";
        let jrt_uri = "jrt:///opt/jdk!/java.base/java/lang/String.class";

        let map1 = UriMap::new(cache.clone());
        let kt_file = map1
            .register_decompiled(kt_uri, "package kotlin\nclass Boolean", Some("kotlin"))
            .unwrap();
        assert!(kt_file.ends_with(".kt"));
        assert!(kt_file.contains("kotlin-"));
        assert_eq!(
            map1.lookup_cached_decompiled(kt_uri).as_deref(),
            Some(kt_file.as_str())
        );
        assert_eq!(map1.lookup_original_uri(&kt_file).as_deref(), Some(kt_uri));

        let jrt_file = map1
            .register_decompiled(jrt_uri, "public final class String {}", Some("java"))
            .unwrap();
        assert!(jrt_file.ends_with(".java"));
        assert!(jrt_file.contains("String-"));

        // Cold restart: fresh UriMap finds cached .kt and .java via disk + verified .uri sidecar
        let map2 = UriMap::new(cache.clone());
        assert_eq!(
            map2.lookup_cached_decompiled(kt_uri).as_deref(),
            Some(kt_file.as_str())
        );
        assert_eq!(
            map2.lookup_cached_decompiled(jrt_uri).as_deref(),
            Some(jrt_file.as_str())
        );

        // Corrupted/mismatched sidecar must NOT return a stale cache hit
        let extracted = file_uri_to_path(&kt_file).unwrap();
        fs::write(sidecar_path(&extracted), "jar:///other.jar!/Other.class").unwrap();
        assert_eq!(UriMap::new(cache.clone()).lookup_cached_decompiled(kt_uri), None);

        // Missing sidecar must also return None cleanly
        fs::remove_file(sidecar_path(&extracted)).unwrap();
        assert_eq!(UriMap::new(cache).lookup_cached_decompiled(kt_uri), None);

        cleanup_dir(&root);
    }

    #[test]
    fn clears_readonly_cache_counts_sources_only_and_preserves_reverse() {
        let root = env::temp_dir().join(format!("kotlin-lsp-clear-{}", std::process::id()));
        cleanup_dir(&root);
        fs::create_dir_all(&root).unwrap();
        let cache = root.join("kotlin-lsp-sources");
        let map = UriMap::new(cache.clone());

        // Missing cache directory returns Ok(0)
        assert_eq!(map.clear_cache().unwrap(), 0);

        let zip_path = make_test_zip(&root, "lib-sources.jar", "pkg/Foo.kt", "class Foo");
        let jar_uri = format!(
            "jar://{}!/pkg/Foo.kt",
            path_to_file_uri(&zip_path).trim_start_matches("file://")
        );
        let extracted_uri = map
            .extract_and_register(&jar_uri, &zip_path.to_string_lossy(), "pkg/Foo.kt")
            .unwrap();
        let decompiled_raw = "jrt:///opt/jdk!/java.base/java/lang/String.class";
        let decompiled_uri = map
            .register_decompiled(decompiled_raw, "class String {}", Some("java"))
            .unwrap();

        // 2 source files + 2 .uri sidecars on disk -> clear_cache counts only the 2 source files
        assert_eq!(map.clear_cache().unwrap(), 2);
        assert!(!file_uri_to_path(&extracted_uri).unwrap().exists());
        assert!(!sidecar_path(&file_uri_to_path(&extracted_uri).unwrap()).exists());
        assert!(!file_uri_to_path(&decompiled_uri).unwrap().exists());
        assert!(!sidecar_path(&file_uri_to_path(&decompiled_uri).unwrap()).exists());

        // Forward cache cleared (decompiled lookup misses)
        assert_eq!(map.lookup_cached_decompiled(decompiled_raw), None);

        // Reverse cache preserved so already-open tabs keep working until closed
        assert_eq!(
            map.lookup_original_uri(&extracted_uri).as_deref(),
            Some(jar_uri.as_str())
        );
        assert_eq!(
            map.lookup_original_uri(&decompiled_uri).as_deref(),
            Some(decompiled_raw)
        );

        // Nested subdirectory cleanup counts non-sidecar files and removes the directory
        let nested = cache.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("Extra.kt"), "class Extra").unwrap();
        fs::write(nested.join("Extra.kt.uri"), "jar:///x.jar!/Extra.kt").unwrap();
        assert_eq!(map.clear_cache().unwrap(), 1);
        assert!(!nested.exists());

        cleanup_dir(&root);
    }

    #[test]
    fn clear_cache_serializes_safely_with_concurrent_register_and_lookup() {
        let root = env::temp_dir().join(format!("kotlin-lsp-conc-{}", std::process::id()));
        cleanup_dir(&root);
        fs::create_dir_all(&root).unwrap();
        let map = UriMap::new(root.join("kotlin-lsp-sources"));

        let mut threads = Vec::new();
        for t in 0..4 {
            let m = map.clone();
            threads.push(std::thread::spawn(move || {
                for i in 0..25 {
                    let uri = format!("jrt:///jdk!/java.base/p/C{t}_{i}.class");
                    if let Some(cached) = m.register_decompiled(&uri, "class C {}", Some("java")) {
                        let _ = m.lookup_cached_decompiled(&uri);
                        assert_eq!(m.lookup_original_uri(&cached).as_deref(), Some(uri.as_str()));
                    }
                }
            }));
        }
        let m_clear = map.clone();
        threads.push(std::thread::spawn(move || {
            for _ in 0..10 {
                let _ = m_clear.clear_cache().unwrap();
            }
        }));

        for th in threads {
            th.join().unwrap();
        }
        let _ = map.clear_cache().unwrap();
        cleanup_dir(&root);
    }

    #[test]
    fn parses_case_insensitive_and_localhost_file_uris_and_checks_cache_prefix() {
        assert_eq!(
            file_uri_to_path("FILE:///Users/dev/my%20app/Main.kt"),
            Some(PathBuf::from("/Users/dev/my app/Main.kt"))
        );
        assert_eq!(
            file_uri_to_path("file://localhost/Users/dev/Main.kt"),
            Some(PathBuf::from("/Users/dev/Main.kt"))
        );
        assert_eq!(
            file_uri_to_path("FILE://LOCALHOST/Users/dev/Main.kt"),
            Some(PathBuf::from("/Users/dev/Main.kt"))
        );
        assert_eq!(file_uri_to_path("jar:///a.jar!/B.kt"), None);

        let root = env::temp_dir().join(format!("kotlin-lsp-iscached-{}", std::process::id()));
        cleanup_dir(&root);
        let cache = root.join("kotlin-lsp-sources");
        fs::create_dir_all(&cache).unwrap();
        let map = UriMap::new(cache.clone());

        assert!(map.is_cached_file_uri(&path_to_file_uri(&cache.join("Foo-123.kt"))));
        // A real workspace directory whose name happens to contain "kotlin-lsp-sources" is NOT cached
        assert!(!map.is_cached_file_uri(&path_to_file_uri(
            &root.join("repo/kotlin-lsp-sources/Main.kt")
        )));
        cleanup_dir(&root);
    }
}

//! Minimal LSP stdio framing (`Content-Length` headers + JSON body).

#![allow(dead_code)]

use serde::Serialize;
use std::io::{self, Read, Write};

pub const CONTENT_LENGTH: &str = "Content-Length";
pub const HEADER_SEP: &[u8] = b"\r\n\r\n";

pub struct LspReader<R> {
    reader: R,
}

impl<R: Read> LspReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    pub fn read_message(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut header_buf = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            match self.reader.read(&mut byte) {
                Ok(0) => return Ok(None),
                Ok(_) => header_buf.push(byte[0]),
                Err(e) => return Err(e),
            }
            if header_buf.ends_with(HEADER_SEP) {
                break;
            }
        }

        let header_str = String::from_utf8_lossy(&header_buf);
        let content_length = header_str
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.trim().eq_ignore_ascii_case(CONTENT_LENGTH) {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);

        let mut content = vec![0u8; content_length];
        self.reader.read_exact(&mut content)?;

        let mut message = header_buf;
        message.extend_from_slice(&content);
        Ok(Some(message))
    }
}

pub fn parse_lsp_content(raw: &[u8]) -> Option<serde_json::Value> {
    let sep_pos = raw.windows(HEADER_SEP.len()).position(|w| w == HEADER_SEP)?;
    serde_json::from_slice(&raw[sep_pos + HEADER_SEP.len()..]).ok()
}

/// Cheap prefilter for whether a raw LSP message might carry an `"id"` field.
/// Callers must still verify the top-level `"id"` key after parsing JSON.
pub fn raw_has_id(raw: &[u8]) -> bool {
    let Some(sep_pos) = raw.windows(HEADER_SEP.len()).position(|w| w == HEADER_SEP) else {
        return false;
    };
    contains_subslice(&raw[sep_pos + HEADER_SEP.len()..], b"\"id\"")
}

pub fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn encode_lsp(value: &impl Serialize) -> String {
    let json = serde_json::to_string(value).unwrap();
    format!("{CONTENT_LENGTH}: {}\r\n\r\n{json}", json.len())
}

pub fn write_raw(w: &mut (impl Write + ?Sized), raw: &[u8]) -> io::Result<()> {
    w.write_all(raw)?;
    w.flush()
}

pub fn write_to_stdout(value: &impl Serialize) {
    let out = encode_lsp(value);
    let mut w = io::stdout().lock();
    let _ = w.write_all(out.as_bytes());
    let _ = w.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn reads_multiple_framed_messages_and_eof() {
        let m1 = encode_lsp(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}));
        let m2 = encode_lsp(&json!({"jsonrpc": "2.0", "method": "initialized"}));
        let mut reader = LspReader::new(Cursor::new(format!("{m1}{m2}").into_bytes()));
        let r1 = reader.read_message().unwrap().unwrap();
        let r2 = reader.read_message().unwrap().unwrap();
        assert_eq!(parse_lsp_content(&r1).unwrap()["id"], 1);
        assert_eq!(parse_lsp_content(&r2).unwrap()["method"], "initialized");
        assert!(reader.read_message().unwrap().is_none());
    }

    #[test]
    fn reads_case_insensitive_content_length_and_extra_headers() {
        let body = r#"{"jsonrpc":"2.0","id":"req-1"}"#;
        let raw = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut reader = LspReader::new(Cursor::new(raw.into_bytes()));
        let msg = reader.read_message().unwrap().unwrap();
        assert_eq!(parse_lsp_content(&msg).unwrap()["id"], "req-1");
    }

    #[test]
    fn raw_has_id_handles_spaces_and_absence() {
        let with_space = b"Content-Length: 26\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\" :1}";
        let notif = b"Content-Length: 38\r\n\r\n{\"jsonrpc\":\"2.0\",\"method\":\"exit\"}";
        assert!(raw_has_id(with_space));
        assert!(!raw_has_id(notif));
    }

    #[test]
    fn contains_subslice_finds_marker() {
        assert!(contains_subslice(
            b"abc/kotlin-lsp-sources/x.kt",
            b"kotlin-lsp-sources"
        ));
        assert!(!contains_subslice(
            b"abc/project/Main.kt",
            b"kotlin-lsp-sources"
        ));
    }
}

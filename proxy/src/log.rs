//! Logging to Zed's LSP "Server Logs" panel via `window/logMessage` notifications.

#![allow(dead_code, unused_macros)]

use serde::Serialize;
use std::sync::OnceLock;

use crate::output::Output;

static OUTPUT: OnceLock<Output> = OnceLock::new();

pub fn init(output: Output) {
    let _ = OUTPUT.set(output);
}

mod message_type {
    pub const ERROR: u8 = 1;
    pub const WARNING: u8 = 2;
    pub const INFO: u8 = 3;
}

#[derive(Serialize)]
struct LogMessageNotification<'a> {
    jsonrpc: &'static str,
    method: &'static str,
    params: LogMessageParams<'a>,
}

#[derive(Serialize)]
struct LogMessageParams<'a> {
    r#type: u8,
    message: &'a str,
}

fn send_log_message(level: u8, message: &str) {
    let notification = LogMessageNotification {
        jsonrpc: "2.0",
        method: "window/logMessage",
        params: LogMessageParams {
            r#type: level,
            message,
        },
    };

    if let Some(output) = OUTPUT.get() {
        output.send_value(&notification);
        return;
    }

    #[cfg(not(test))]
    {
        use std::io::{self, Write};
        let encoded = crate::lsp::encode_lsp(&notification);
        let mut w = io::stdout().lock();
        let _ = w.write_all(encoded.as_bytes());
        let _ = w.flush();
    }
}

pub fn error(message: &str) {
    send_log_message(message_type::ERROR, message);
}

pub fn warn(message: &str) {
    send_log_message(message_type::WARNING, message);
}

pub fn info(message: &str) {
    send_log_message(message_type::INFO, message);
}

macro_rules! lsp_error {
    ($($arg:tt)*) => {
        $crate::log::error(&format!($($arg)*))
    };
}

macro_rules! lsp_warn {
    ($($arg:tt)*) => {
        $crate::log::warn(&format!($($arg)*))
    };
}

macro_rules! lsp_info {
    ($($arg:tt)*) => {
        $crate::log::info(&format!($($arg)*))
    };
}

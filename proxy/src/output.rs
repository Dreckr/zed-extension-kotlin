//! Dedicated serialized stdout writer thread for LSP responses and log notifications.

#![allow(dead_code)]

use serde::Serialize;
use std::{
    io::{self, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
};

use crate::lsp::{encode_lsp, write_raw};

enum OutputMsg {
    Raw(Vec<u8>),
    Shutdown(mpsc::SyncSender<()>),
}

#[derive(Clone)]
pub struct Output {
    tx: mpsc::Sender<OutputMsg>,
    failed: Arc<AtomicBool>,
}

impl Output {
    pub fn start() -> Self {
        Self::start_with_writer(Box::new(io::stdout()))
    }

    pub fn start_with_writer(mut writer: Box<dyn Write + Send>) -> Self {
        let (tx, rx) = mpsc::channel::<OutputMsg>();
        let failed = Arc::new(AtomicBool::new(false));
        let failed_bg = Arc::clone(&failed);

        thread::spawn(move || {
            for msg in rx {
                match msg {
                    OutputMsg::Raw(bytes) => {
                        if !failed_bg.load(Ordering::Relaxed)
                            && write_raw(&mut *writer, &bytes).is_err()
                        {
                            failed_bg.store(true, Ordering::Relaxed);
                        }
                    }
                    OutputMsg::Shutdown(ack) => {
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        });

        Self { tx, failed }
    }

    pub fn send_raw(&self, raw: Vec<u8>) {
        if self.tx.send(OutputMsg::Raw(raw)).is_err() {
            self.failed.store(true, Ordering::Relaxed);
        }
    }

    pub fn send_value(&self, value: &impl Serialize) {
        self.send_raw(encode_lsp(value).into_bytes());
    }

    pub fn shutdown(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(OutputMsg::Shutdown(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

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

    #[test]
    fn serializes_mixed_raw_and_value_messages_in_order_and_shuts_down() {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let out = Output::start_with_writer(Box::new(SharedBuf(Arc::clone(&buf))));
        let raw = encode_lsp(&json!({"jsonrpc":"2.0","id":1,"result":null})).into_bytes();
        out.send_raw(raw);
        out.send_value(&json!({"jsonrpc":"2.0","id":2,"result":"ok"}));
        out.shutdown();

        assert!(!out.failed());
        let written = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let pos1 = written.find("\"id\":1").unwrap();
        let pos2 = written.find("\"id\":2").unwrap();
        assert!(pos1 < pos2);
    }
}

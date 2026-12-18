//! Proxy-originated JSON-RPC request ID registry and oneshot response router.

#![allow(dead_code)]

use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Mutex,
    },
};

pub const PROXY_ID_PREFIX: &str = "kotlin-lsp-proxy-";

pub struct PendingResponses {
    next_id: AtomicU64,
    waiters: Mutex<HashMap<String, mpsc::SyncSender<Value>>>,
}

impl PendingResponses {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            waiters: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_proxy_id(id: &Value) -> bool {
        id.as_str()
            .is_some_and(|s| s.starts_with(PROXY_ID_PREFIX))
    }

    pub fn register(&self) -> (String, mpsc::Receiver<Value>) {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("{PROXY_ID_PREFIX}{seq}");
        let (tx, rx) = mpsc::sync_channel(1);
        self.waiters.lock().unwrap().insert(id.clone(), tx);
        (id, rx)
    }

    pub fn complete(&self, id: &str, msg: Value) -> bool {
        if let Some(tx) = self.waiters.lock().unwrap().remove(id) {
            let _ = tx.send(msg);
            true
        } else {
            false
        }
    }

    pub fn remove(&self, id: &str) {
        self.waiters.lock().unwrap().remove(id);
    }

    pub fn clear(&self) {
        self.waiters.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registers_routes_and_unblocks_waiters_on_clear() {
        let pending = PendingResponses::new();
        let (id1, rx1) = pending.register();
        let (id2, rx2) = pending.register();
        assert!(id1.starts_with(PROXY_ID_PREFIX));
        assert_ne!(id1, id2);
        assert!(PendingResponses::is_proxy_id(&json!(id1)));
        assert!(!PendingResponses::is_proxy_id(&json!(1)));

        assert!(pending.complete(&id1, json!({"id": id1, "result": {"code": "ok"}})));
        assert_eq!(rx1.recv().unwrap()["result"]["code"], "ok");
        assert!(!pending.complete(&id1, json!({})));

        // clear() drops remaining senders so blocked waiters wake up immediately
        pending.clear();
        assert!(rx2.recv().is_err());
    }
}

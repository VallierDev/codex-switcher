//! Server-side record of phone anchors reported by client Macs.
//!
//! A client's phone anchor lives only in that client's store, yet the Server picks
//! accounts for every client. Without this record the Server treats the anchor as
//! an ordinary account and can exhaust it, which disables the client's Codex.app
//! composer. Routing only: this never changes disk auth or `is_session_anchor`.
use crate::account::AccountStore;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Kept across a client's absence so a powered-off Mac's anchor is not drained
/// while it cannot report. Clients refresh this while running.
const TTL_SECS: i64 = 7 * 86400;
/// Reports arrive every sync cycle; persist only when the stored time is stale.
const SAVE_EVERY_SECS: i64 = 3600;

fn path() -> PathBuf {
    AccountStore::config_path().with_file_name("client-anchors.json")
}

fn registry() -> &'static Mutex<BTreeMap<String, i64>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, i64>>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        // Unit tests must never read a developer's real Server record.
        let loaded = if cfg!(test) {
            BTreeMap::new()
        } else {
            std::fs::read(path())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default()
        };
        Mutex::new(loaded)
    })
}

fn save(map: &BTreeMap<String, i64>) {
    if cfg!(test) {
        return;
    }
    let target = path();
    let temporary = target.with_extension("json.tmp");
    let result = serde_json::to_vec_pretty(map)
        .map_err(|e| e.to_string())
        .and_then(|bytes| std::fs::write(&temporary, bytes).map_err(|e| e.to_string()))
        .and_then(|_| std::fs::rename(&temporary, &target).map_err(|e| e.to_string()));
    if let Err(error) = result {
        eprintln!("[ClientAnchors] 保存失败: {error}");
    }
}

pub fn report(id: &str, now: i64) {
    let Ok(mut map) = registry().lock() else { return };
    let previous = map.insert(id.to_string(), now);
    map.retain(|_, seen| now - *seen <= TTL_SECS);
    if previous.is_none() {
        println!("[ClientAnchors] 记录客户端手机锚: {id}");
    }
    if previous.is_none_or(|seen| now - seen >= SAVE_EVERY_SECS) {
        save(&map);
    }
}

pub fn clear(id: &str) {
    let Ok(mut map) = registry().lock() else { return };
    if map.remove(id).is_some() {
        println!("[ClientAnchors] 移除客户端手机锚: {id}");
        save(&map);
    }
}

pub fn contains(id: &str, now: i64) -> bool {
    registry()
        .lock()
        .ok()
        .and_then(|map| map.get(id).copied())
        .is_some_and(|seen| now - seen <= TTL_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_anchor_expires_and_can_be_cleared() {
        let id = "client-anchor-test";
        report(id, 1_000);
        assert!(contains(id, 1_000 + TTL_SECS));
        assert!(!contains(id, 1_001 + TTL_SECS));
        report(id, 2_000);
        clear(id);
        assert!(!contains(id, 2_000));
    }
}

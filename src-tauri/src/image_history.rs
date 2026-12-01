//! Append-only, credential-free image accounting. Calendar days are Asia/Taipei.
use chrono::{FixedOffset, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static WRITER: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageEvent {
    pub event_id: String,
    pub timestamp: i64,
    pub request_id: String,
    pub attempt_id: String,
    pub account_id: String,
    pub account_name: String,
    pub plan: String,
    pub model: String,
    pub operation: String,
    pub outcome: String,
    pub images: u64,
    pub status: Option<u16>,
    pub duration_ms: Option<u64>,
    pub resets_at: Option<i64>,
    pub limit_window_minutes: Option<i64>,
    pub task_id: Option<String>,
    pub quality: Option<String>,
    pub size: Option<String>,
    pub source: String,
}

pub fn directory() -> PathBuf {
    crate::account::AccountStore::config_path().with_file_name("image-history")
}

fn day(timestamp: i64) -> String {
    FixedOffset::east_opt(8 * 3600)
        .unwrap()
        .timestamp_opt(timestamp, 0)
        .single()
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn append_to(root: &Path, event: &ImageEvent) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let path = root.join(format!("{}.jsonl", day(event.timestamp)));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| e.to_string())?;
    let mut bytes = serde_json::to_vec(event).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    file.write_all(&bytes).map_err(|e| e.to_string())
}

pub fn append(event: &ImageEvent) {
    let Ok(_guard) = WRITER.lock() else {
        return;
    };
    if let Err(error) = append_to(&directory(), event) {
        eprintln!("[ImageHistory] append failed: {error}");
    }
}

/// A started call always has a terminal record, even on client cancellation.
/// No replay is introduced by this observer.
pub struct Attempt {
    event: ImageEvent,
    started: std::time::Instant,
    finished: bool,
}

impl Attempt {
    pub fn start(mut event: ImageEvent) -> Self {
        event.timestamp = Utc::now().timestamp();
        event.event_id = uuid::Uuid::new_v4().to_string();
        event.attempt_id = uuid::Uuid::new_v4().to_string();
        event.outcome = "started".into();
        append(&event);
        Self {
            event,
            started: std::time::Instant::now(),
            finished: false,
        }
    }

    pub fn finish(
        &mut self,
        outcome: &str,
        status: Option<u16>,
        images: u64,
        resets_at: Option<i64>,
        window: Option<i64>,
    ) {
        if self.finished {
            return;
        }
        self.event.event_id = uuid::Uuid::new_v4().to_string();
        self.event.timestamp = Utc::now().timestamp();
        self.event.outcome = outcome.into();
        self.event.status = status;
        self.event.images = images;
        self.event.resets_at = resets_at;
        self.event.limit_window_minutes = window;
        self.event.duration_ms =
            Some(self.started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        append(&self.event);
        self.finished = true;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.finished {
            self.finish("unknown", None, 0, None, None);
        }
    }
}

/// Preserve the earlier 24h success observations once, with deterministic IDs.
/// No historical 429 timestamps or attempt counts are invented.
pub fn import_legacy(store: &crate::account::AccountStore) {
    let Ok(_guard) = WRITER.lock() else {
        return;
    };
    let root = directory();
    if root.join("legacy-imported.json").exists() {
        return;
    }
    let path = crate::account::AccountStore::config_path().with_file_name("image-limits.json");
    let data = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(v) => v,
            Err(_) => return,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => return,
    };
    if let Some(accounts) = data.get("successes").and_then(|v| v.as_object()) {
        for (id, rows) in accounts {
            let Some(rows) = rows.as_array() else {
                continue;
            };
            let mut ordinals = BTreeMap::new();
            for row in rows {
                let (Some(ts), Some(n)) = (
                    row.get(0).and_then(|v| v.as_i64()),
                    row.get(1).and_then(|v| v.as_u64()),
                ) else {
                    continue;
                };
                let ordinal = ordinals.entry(ts).or_insert(0u64);
                let event_id = format!("legacy:{id}:{ts}:{}", *ordinal);
                *ordinal += 1;
                let account = store.accounts.get(id);
                let event = ImageEvent {
                    event_id,
                    timestamp: ts,
                    request_id: String::new(),
                    attempt_id: String::new(),
                    account_id: id.clone(),
                    account_name: account
                        .map(|a| a.name.clone())
                        .unwrap_or_else(|| id.clone()),
                    plan: account
                        .and_then(|a| a.cached_quota.as_ref())
                        .map(|q| q.plan_type.clone())
                        .unwrap_or_default(),
                    model: String::new(),
                    operation: String::new(),
                    outcome: "legacy_success".into(),
                    images: n,
                    status: None,
                    duration_ms: None,
                    resets_at: None,
                    limit_window_minutes: None,
                    task_id: None,
                    quality: None,
                    size: None,
                    source: "legacy_cache".into(),
                };
                if append_to(&root, &event).is_err() {
                    return;
                }
            }
        }
    }
    if std::fs::create_dir_all(&root).is_ok() {
        let _ = std::fs::write(
            root.join("legacy-imported.json"),
            serde_json::json!({"at":Utc::now().timestamp()}).to_string(),
        );
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DailyRow {
    pub day: String,
    pub account_id: String,
    pub account_name: String,
    pub plan: String,
    pub attempts: u64,
    pub successes: u64,
    pub images: u64,
    pub imported_images: u64,
    pub rate_limits: u64,
    pub capacity: u64,
    pub errors: u64,
    pub unknown: u64,
    pub pending: u64,
    pub local_blocks: u64,
    pub last_reset_at: Option<i64>,
    pub last_limit_window_minutes: Option<i64>,
    pub last_event_at: i64,
    pub last_limit_at: i64,
    pub total_duration_ms: u64,
    pub timed_successes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub timezone: String,
    pub from_day: String,
    pub rows: Vec<DailyRow>,
    pub recent: Vec<ImageEvent>,
    pub sources: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub remote_cached_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
pub struct RemoteCache {
    pub saved_at: i64,
    pub report: Report,
}

pub fn remote_cache_key(
    primary: &str,
    fallback: &str,
    secret: &str,
    days: u32,
    account: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};
    // Changes to server identity, auth, or filters must never share snapshots.
    let identity = serde_json::json!([primary, fallback, secret, days.clamp(1, 90), account]);
    format!("{:x}", Sha256::digest(identity.to_string().as_bytes()))
}

fn cache_directory() -> PathBuf {
    crate::account::AccountStore::config_path().with_file_name("image-history-cache")
}

fn save_cache_to(root: &Path, key: &str, report: &Report) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let data = serde_json::to_vec(&RemoteCache {
        saved_at: Utc::now().timestamp(),
        report: report.clone(),
    })
    .map_err(|e| e.to_string())?;
    let temporary = root.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary).map_err(|e| e.to_string())?;
    file.write_all(&data).map_err(|e| e.to_string())?;
    std::fs::rename(temporary, root.join(format!("{key}.json"))).map_err(|e| e.to_string())
}
pub fn cache_remote(key: &str, report: &Report) {
    if let Err(e) = save_cache_to(&cache_directory(), key, report) {
        eprintln!("[ImageHistory] snapshot cache write failed: {e}");
    }
}
pub fn read_remote_cache(key: &str) -> Option<RemoteCache> {
    serde_json::from_slice(&std::fs::read(cache_directory().join(format!("{key}.json"))).ok()?).ok()
}

fn summarize(events: Vec<ImageEvent>, from: &str, account: Option<&str>) -> Report {
    let mut seen = HashSet::new();
    let mut events: Vec<_> = events
        .into_iter()
        .filter(|e| {
            day(e.timestamp).as_str() >= from
                && account.is_none_or(|id| e.account_id == id)
                && seen.insert(e.event_id.clone())
        })
        .collect();
    events.sort_by_key(|e| e.timestamp);
    let terminals: HashSet<_> = events
        .iter()
        .filter(|e| e.outcome != "started" && !e.attempt_id.is_empty())
        .map(|e| e.attempt_id.clone())
        .collect();
    let mut rows = BTreeMap::<(String, String), DailyRow>::new();
    for e in &events {
        let key = (day(e.timestamp), e.account_id.clone());
        let row = rows.entry(key.clone()).or_insert_with(|| DailyRow {
            day: key.0,
            account_id: e.account_id.clone(),
            account_name: e.account_name.clone(),
            plan: e.plan.clone(),
            ..Default::default()
        });
        if e.timestamp >= row.last_event_at {
            row.last_event_at = e.timestamp;
            row.account_name = e.account_name.clone();
            row.plan = e.plan.clone();
        }
        match e.outcome.as_str() {
            "started" => {
                row.attempts += 1;
                if !terminals.contains(&e.attempt_id) {
                    row.pending += 1;
                }
            }
            "success" => {
                row.successes += 1;
                row.images += e.images;
                if let Some(ms) = e.duration_ms {
                    row.total_duration_ms += ms;
                    row.timed_successes += 1;
                }
            }
            "legacy_success" => {
                row.images += e.images;
                row.imported_images += e.images;
            }
            "rate_limited" => {
                row.rate_limits += 1;
                row.last_limit_at = e.timestamp;
                row.last_reset_at = e.resets_at;
                row.last_limit_window_minutes = e.limit_window_minutes;
            }
            "capacity" => row.capacity += 1,
            "unknown" => row.unknown += 1,
            "local_block" => row.local_blocks += 1,
            _ => row.errors += 1,
        }
    }
    events.retain(|e| e.outcome != "started");
    events.reverse();
    events.truncate(200);
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by(|a, b| {
        b.day
            .cmp(&a.day)
            .then(b.images.cmp(&a.images))
            .then(a.account_id.cmp(&b.account_id))
    });
    Report {
        timezone: "Asia/Taipei".into(),
        from_day: from.into(),
        rows,
        recent: events,
        sources: vec!["local".into()],
        warnings: vec![],
        remote_cached_at: None,
    }
}

fn read_from(root: &Path, days: u32, now: i64, account: Option<&str>) -> Report {
    let days = days.clamp(1, 90);
    let from = day(now - i64::from(days - 1) * 86400);
    let mut events = Vec::new();
    let mut warnings = Vec::new();
    for offset in 0..days {
        // Read only requested daily files, never the lifetime log.
        let path = root.join(format!("{}.jsonl", day(now - i64::from(offset) * 86400)));
        match std::fs::File::open(&path) {
            Ok(file) => {
                for line in std::io::BufReader::new(file).lines() {
                    match line {
                        Ok(line) => match serde_json::from_str(&line) {
                            Ok(event) => events.push(event),
                            Err(_) => {
                                if warnings.is_empty() {
                                    warnings
                                        .push("Some incomplete log records were skipped".into());
                                }
                            }
                        },
                        Err(_) => {
                            warnings.push("Could not read every log record".into());
                            break;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => warnings.push(format!(
                "Could not read {}",
                path.file_name().unwrap().to_string_lossy()
            )),
        }
    }
    let mut report = summarize(events, &from, account);
    report.warnings = warnings;
    report
}

pub fn report(days: u32, account: Option<&str>) -> Report {
    read_from(&directory(), days, Utc::now().timestamp(), account)
}

pub fn merge(mut local: Report, remote: Report) -> Report {
    local.remote_cached_at = remote.remote_cached_at;
    let mut rows: BTreeMap<_, _> = local
        .rows
        .into_iter()
        .map(|r| ((r.day.clone(), r.account_id.clone()), r))
        .collect();
    for r in remote.rows {
        let row = rows
            .entry((r.day.clone(), r.account_id.clone()))
            .or_insert_with(|| DailyRow {
                day: r.day.clone(),
                account_id: r.account_id.clone(),
                account_name: r.account_name.clone(),
                plan: r.plan.clone(),
                ..Default::default()
            });
        row.attempts += r.attempts;
        row.successes += r.successes;
        row.images += r.images;
        row.imported_images += r.imported_images;
        row.rate_limits += r.rate_limits;
        row.capacity += r.capacity;
        row.errors += r.errors;
        row.unknown += r.unknown;
        row.pending += r.pending;
        row.local_blocks += r.local_blocks;
        row.total_duration_ms += r.total_duration_ms;
        row.timed_successes += r.timed_successes;
        if r.last_limit_at > row.last_limit_at {
            row.last_limit_at = r.last_limit_at;
            row.last_reset_at = r.last_reset_at;
            row.last_limit_window_minutes = r.last_limit_window_minutes;
        }
        if r.last_event_at > row.last_event_at {
            row.last_event_at = r.last_event_at;
            row.account_name = r.account_name;
            row.plan = r.plan;
        }
    }
    local.rows = rows.into_values().collect();
    local.rows.sort_by(|a, b| {
        b.day
            .cmp(&a.day)
            .then(b.images.cmp(&a.images))
            .then(a.account_id.cmp(&b.account_id))
    });
    let mut seen: HashSet<_> = local.recent.iter().map(|e| e.event_id.clone()).collect();
    local.recent.extend(
        remote
            .recent
            .into_iter()
            .filter(|e| seen.insert(e.event_id.clone())),
    );
    local.recent.sort_by_key(|e| std::cmp::Reverse(e.timestamp));
    local.recent.truncate(200);
    local.sources.push("mini_mac".into());
    local.warnings.extend(remote.warnings);
    local
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(ts: i64, id: &str, outcome: &str, images: u64) -> ImageEvent {
        ImageEvent {
            event_id: uuid::Uuid::new_v4().to_string(),
            timestamp: ts,
            request_id: "request".into(),
            attempt_id: id.into(),
            account_id: "account".into(),
            account_name: "Test".into(),
            plan: "team".into(),
            model: "image".into(),
            operation: "edits".into(),
            outcome: outcome.into(),
            images,
            status: None,
            duration_ms: Some(100),
            resets_at: Some(ts + 100),
            limit_window_minutes: Some(1440),
            task_id: None,
            quality: None,
            size: None,
            source: "proxy".into(),
        }
    }
    #[test]
    fn calendar_day_and_attempts_are_not_image_counts() {
        let ts = Utc
            .with_ymd_and_hms(2026, 11, 29, 15, 59, 59)
            .unwrap()
            .timestamp();
        assert_eq!(day(ts), "2026-11-29");
        assert_eq!(day(ts + 1), "2026-11-30");
        let a = event(ts, "a", "started", 0);
        let b = event(ts, "a", "rate_limited", 0);
        let c = event(ts + 2, "b", "success", 3);
        let report = summarize(vec![a, b.clone(), b, c], "2026-11-29", None);
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.rows[0].images, 3);
        assert_eq!(report.rows[1].rate_limits, 1);
        assert_eq!(report.rows[1].attempts, 1);
        assert_eq!(report.rows[1].pending, 0);
    }
    #[test]
    fn survives_disk_reload_and_ignores_corrupt_tail() {
        let root = std::env::temp_dir().join(format!("image-history-{}", uuid::Uuid::new_v4()));
        let now = Utc::now().timestamp();
        append_to(&root, &event(now, "a", "success", 2)).unwrap();
        let path = root.join(format!("{}.jsonl", day(now)));
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(b"{broken\n")
            .unwrap();
        let r = read_from(&root, 1, now, None);
        assert_eq!(r.rows[0].images, 2);
        assert_eq!(r.warnings.len(), 1);
        assert!(read_from(&root, 1, now, Some("other")).rows.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn merging_hosts_preserves_daily_counts_and_recent_limit() {
        let now = Utc::now().timestamp();
        let a = summarize(vec![event(now, "a", "success", 2)], "2000-01-01", None);
        let b = summarize(
            vec![event(now + 1, "b", "rate_limited", 0)],
            "2000-01-01",
            None,
        );
        let r = merge(a, b);
        assert_eq!(r.rows[0].images, 2);
        assert_eq!(r.rows[0].rate_limits, 1);
        assert_eq!(r.recent.len(), 2);
    }

    #[test]
    fn remote_cache_is_private_and_scoped_by_server_auth_and_filters() {
        let key = remote_cache_key("http://primary", "http://fallback", "secret-a", 7, None);
        assert_ne!(
            key,
            remote_cache_key("http://primary", "http://fallback", "secret-b", 7, None)
        );
        assert_ne!(
            key,
            remote_cache_key("http://primary", "http://fallback", "secret-a", 1, None)
        );
        assert_ne!(
            key,
            remote_cache_key(
                "http://primary",
                "http://fallback",
                "secret-a",
                7,
                Some("account")
            )
        );
        let root =
            std::env::temp_dir().join(format!("image-history-cache-{}", uuid::Uuid::new_v4()));
        let report = summarize(
            vec![event(Utc::now().timestamp(), "a", "success", 3)],
            "2000-01-01",
            None,
        );
        save_cache_to(&root, &key, &report).unwrap();
        let path = root.join(format!("{key}.json"));
        let bytes = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("secret-a"));
        let cache: RemoteCache = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(cache.report.rows[0].images, 3);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

//! 并发统计：记录经过本机代理的在途请求，回答「是不是我们自己打得太凶」。
//!
//! - HTTP：一个 POST 从进来算到响应体（含 SSE 流）结束。
//! - WebSocket：连接本身单独计数；每一轮从 client 的 `response.create` 算到上游
//!   `response.completed` / `response.failed` / `response.incomplete` / `error`。
//!
//! 按来源（对端 IP，可在设置 `concurrency_source_labels` 里起名，回环地址叫「本机」）、
//! 客户端（`x-codex-switcher-client` / `originator` / User-Agent）、模型、账号分组，
//! 并按分钟保留最近 `KEEP_MINUTES` 分钟的请求数、并发峰值和上游错误码（内存，重启清零）。
//!
//! 详细日志：每个请求 / WS 连接 / 握手失败 / 每分钟汇总各写一行 JSON 到
//! `~/.codex-switcher/concurrency-logs/events-YYYY-MM-DD.jsonl`，保留 `LOG_KEEP_DAYS` 天，
//! 用 `scripts/analyze-concurrency.py` 分析拒绝和并发、账号、模型、时段的关系。

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeZone};
use serde_json::{json, Value};

const KEEP_MINUTES: usize = 180;
const ACTIVE_LIST_LIMIT: usize = 60;
const LOG_KEEP_DAYS: i64 = 30;
const RECENT_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub source: String,
    pub client: String,
    /// 客户端会话 id（`session_id` / `conversation_id` 头），用来把同一会话的重试串起来。
    pub session: Option<String>,
}

/// 账号在请求那一刻的状态，写进日志。
#[derive(Clone, Debug, Default)]
pub struct AccountMeta {
    pub name: String,
    pub plan: Option<String>,
    pub five_hour_left: Option<f64>,
    pub weekly_left: Option<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Http,
    WsTurn,
    WsConn,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Http => "http",
            Kind::WsTurn => "ws",
            Kind::WsConn => "ws_conn",
        }
    }
}

struct ErrorNote {
    code: String,
    message: Option<String>,
    at_ms: u64,
}

struct Entry {
    kind: Kind,
    tag: Tag,
    path: String,
    model: Option<String>,
    account: Option<String>,
    meta: Option<AccountMeta>,
    started: Instant,
    started_at: i64,
    started_wall: DateTime<Local>,
    conn: Option<u64>,
    turn: u32,
    turns: u32,
    conc: u32,
    conc_source: u32,
    conc_account: Option<u32>,
    conc_model: Option<u32>,
    ws_conns: u32,
    starts_60s: u32,
    starts_60s_source: u32,
    starts_60s_account: Option<u32>,
    first_byte_ms: Option<u64>,
    status: Option<u16>,
    end: Option<&'static str>,
    errors: Vec<ErrorNote>,
    upstream: serde_json::Map<String, Value>,
}

#[derive(Default, Clone)]
struct Minute {
    minute: i64,
    started: u32,
    finished: u32,
    duration_ms: u64,
    peak: u32,
    by_source: BTreeMap<String, u32>,
    by_model: BTreeMap<String, u32>,
    by_account: BTreeMap<String, u32>,
    peak_by_source: BTreeMap<String, u32>,
    errors: BTreeMap<String, u32>,
    errors_by_source: BTreeMap<String, u32>,
}

struct Recent {
    at: Instant,
    id: u64,
    source: String,
    account: Option<String>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<u64, Entry>,
    minutes: VecDeque<Minute>,
    recent: VecDeque<Recent>,
}

struct Tracker {
    next: AtomicU64,
    inner: Mutex<Inner>,
}

fn tracker() -> &'static Tracker {
    static T: OnceLock<Tracker> = OnceLock::new();
    T.get_or_init(|| Tracker { next: AtomicU64::new(1), inner: Mutex::new(Inner::default()) })
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

// ── 日志写入：单独线程追加 JSONL，不阻塞代理 ──

pub fn log_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".codex-switcher").join("concurrency-logs"))
}

fn log_sender() -> Option<&'static Mutex<mpsc::Sender<String>>> {
    static TX: OnceLock<Option<Mutex<mpsc::Sender<String>>>> = OnceLock::new();
    TX.get_or_init(|| {
        if cfg!(test) {
            return None;
        }
        let dir = log_dir()?;
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::Builder::new()
            .name("concurrency-log".into())
            .spawn(move || writer_loop(dir, rx))
            .ok()?;
        Some(Mutex::new(tx))
    })
    .as_ref()
}

fn writer_loop(dir: PathBuf, rx: mpsc::Receiver<String>) {
    let _ = std::fs::create_dir_all(&dir);
    let mut day = String::new();
    let mut file: Option<std::fs::File> = None;
    for line in rx {
        let today = Local::now().format("%Y-%m-%d").to_string();
        if today != day || file.is_none() {
            day = today;
            prune_logs(&dir);
            file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(format!("events-{}.jsonl", day)))
                .ok();
        }
        if let Some(f) = file.as_mut() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }
}

fn prune_logs(dir: &PathBuf) {
    let cutoff = (Local::now() - chrono::Duration::days(LOG_KEEP_DAYS)).format("%Y-%m-%d").to_string();
    let Ok(read) = std::fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(date) = name.strip_prefix("events-").and_then(|n| n.strip_suffix(".jsonl")) {
            if date < cutoff.as_str() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn log_event(v: Value) {
    if let Some(tx) = log_sender() {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(v.to_string());
        }
    }
}

fn wall(t: DateTime<Local>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
}

impl Inner {
    fn minute(&mut self, now: i64) -> &mut Minute {
        let m = now - now.rem_euclid(60);
        if self.minutes.back().map(|b| b.minute) != Some(m) {
            if let Some(done) = self.minutes.back() {
                log_event(minute_line(done, self.entries.values().filter(|e| e.kind == Kind::WsConn).count()));
            }
            self.minutes.push_back(Minute { minute: m, ..Default::default() });
            while self.minutes.len() > KEEP_MINUTES {
                self.minutes.pop_front();
            }
        }
        self.minutes.back_mut().expect("minute just pushed")
    }

    fn active(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values().filter(|e| e.kind != Kind::WsConn)
    }

    fn note_peak(&mut self, now: i64) {
        let total = self.active().count() as u32;
        let mut per_source: BTreeMap<String, u32> = BTreeMap::new();
        for e in self.active() {
            *per_source.entry(e.tag.source.clone()).or_default() += 1;
        }
        let minute = self.minute(now);
        minute.peak = minute.peak.max(total);
        for (source, n) in per_source {
            let slot = minute.peak_by_source.entry(source).or_default();
            *slot = (*slot).max(n);
        }
    }

    fn prune_recent(&mut self) {
        while self.recent.front().is_some_and(|r| r.at.elapsed() > RECENT_WINDOW) {
            self.recent.pop_front();
        }
    }
}

fn minute_line(m: &Minute, ws_conns: usize) -> Value {
    json!({
        "type": "minute",
        "ts": Local.timestamp_opt(m.minute, 0).single().map(wall),
        "started": m.started,
        "finished": m.finished,
        "avg_ms": if m.finished > 0 { m.duration_ms / m.finished as u64 } else { 0 },
        "peak": m.peak,
        "ws_conns": ws_conns,
        "by_source": m.by_source,
        "by_model": m.by_model,
        "by_account": m.by_account,
        "peak_by_source": m.peak_by_source,
        "errors": m.errors,
        "errors_by_source": m.errors_by_source,
    })
}

/// 在途期间持有；drop 即结束。
pub struct Guard {
    id: u64,
}

impl Guard {
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        finish(self.id);
    }
}

pub fn begin(kind: Kind, tag: Tag, path: &str) -> Guard {
    begin_in(kind, tag, path, None)
}

fn begin_in(kind: Kind, tag: Tag, path: &str, conn: Option<u64>) -> Guard {
    let t = tracker();
    let id = t.next.fetch_add(1, Ordering::Relaxed);
    let now = now_secs();
    if let Ok(mut inner) = t.inner.lock() {
        let mut turn = 0;
        if kind != Kind::WsConn {
            let minute = inner.minute(now);
            minute.started += 1;
            *minute.by_source.entry(tag.source.clone()).or_default() += 1;
            inner.prune_recent();
            inner.recent.push_back(Recent { at: Instant::now(), id, source: tag.source.clone(), account: None });
            if let Some(conn) = conn.and_then(|c| inner.entries.get_mut(&c)) {
                conn.turns += 1;
                turn = conn.turns;
            }
        }
        let conc = inner.active().count() as u32 + u32::from(kind != Kind::WsConn);
        let conc_source = inner.active().filter(|e| e.tag.source == tag.source).count() as u32
            + u32::from(kind != Kind::WsConn);
        let ws_conns = inner.entries.values().filter(|e| e.kind == Kind::WsConn).count() as u32;
        let starts_60s = inner.recent.len() as u32;
        let starts_60s_source = inner.recent.iter().filter(|r| r.source == tag.source).count() as u32;
        inner.entries.insert(
            id,
            Entry {
                kind,
                tag,
                path: clip(path, 120),
                model: None,
                account: None,
                meta: None,
                started: Instant::now(),
                started_at: now,
                started_wall: Local::now(),
                conn,
                turn,
                turns: 0,
                conc,
                conc_source,
                conc_account: None,
                conc_model: None,
                ws_conns,
                starts_60s,
                starts_60s_source,
                starts_60s_account: None,
                first_byte_ms: None,
                status: None,
                end: None,
                errors: Vec::new(),
                upstream: serde_json::Map::new(),
            },
        );
        if kind != Kind::WsConn {
            inner.note_peak(now);
        }
    }
    Guard { id }
}

fn entry_line(id: u64, e: &Entry) -> Value {
    let dur = e.started.elapsed();
    let errors: Vec<Value> = e
        .errors
        .iter()
        .map(|n| json!({"code": n.code, "msg": n.message, "at_ms": n.at_ms}))
        .collect();
    let default_end = match e.kind {
        Kind::Http => "done",
        Kind::WsTurn => "conn_closed",
        Kind::WsConn => "closed",
    };
    let meta = e.meta.clone().unwrap_or_default();
    json!({
        "type": if e.kind == Kind::WsConn { "ws_conn" } else { "req" },
        "ts": wall(e.started_wall),
        "id": id,
        "kind": e.kind.label(),
        "source": e.tag.source,
        "client": e.tag.client,
        "session": e.tag.session,
        "conn": e.conn,
        "turn": if e.kind == Kind::WsTurn { Some(e.turn) } else { None },
        "turns": if e.kind == Kind::WsConn { Some(e.turns) } else { None },
        "path": e.path,
        "model": e.model,
        "account": e.account,
        "account_name": e.meta.as_ref().map(|m| m.name.clone()),
        "plan": meta.plan,
        "five_left": meta.five_hour_left,
        "week_left": meta.weekly_left,
        "conc": e.conc,
        "conc_source": e.conc_source,
        "conc_account": e.conc_account,
        "conc_model": e.conc_model,
        "ws_conns": e.ws_conns,
        "starts_60s": e.starts_60s,
        "starts_60s_source": e.starts_60s_source,
        "starts_60s_account": e.starts_60s_account,
        "ttfb_ms": e.first_byte_ms,
        "dur_ms": ms(dur),
        "status": e.status,
        "end": e.end.unwrap_or(default_end),
        "ok": e.errors.is_empty() && e.status.map_or(true, |s| s < 400) && !matches!(e.end, Some("failed" | "error" | "incomplete")),
        "errors": errors,
        "upstream": e.upstream,
    })
}

/// 跟某条请求/某一轮同生共死的对象（目前是单号限流名额）。finish 时一起释放。
fn held() -> &'static Mutex<HashMap<u64, Vec<crate::account_limit::Permit>>> {
    static H: OnceLock<Mutex<HashMap<u64, Vec<crate::account_limit::Permit>>>> = OnceLock::new();
    H.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 当前请求（HTTP）或当前这一轮（WS）是否已经占了这个号的名额（重试时别再占一次）。
pub fn current_holds(account: &str) -> bool {
    let Some(id) = current_entry_id() else { return false };
    held()
        .lock()
        .map(|h| h.get(&id).is_some_and(|v| v.iter().any(|p| p.account() == account)))
        .unwrap_or(false)
}

/// 把名额挂到当前请求/当前这一轮上，结束时自动归还。没有上下文时直接丢弃（立即归还）。
pub fn hold_current(permit: crate::account_limit::Permit) {
    let Some(id) = current_entry_id() else { return };
    if let Ok(mut h) = held().lock() {
        h.entry(id).or_default().push(permit);
    }
}

fn finish(id: u64) {
    let released = held().lock().ok().and_then(|mut h| h.remove(&id));
    drop(released);
    let now = now_secs();
    if let Ok(mut inner) = tracker().inner.lock() {
        if let Some(entry) = inner.entries.remove(&id) {
            log_event(entry_line(id, &entry));
            if entry.kind != Kind::WsConn {
                let minute = inner.minute(now);
                minute.finished += 1;
                minute.duration_ms += ms(entry.started.elapsed());
            }
        }
    }
}

/// 补上模型和账号（HTTP 在选号后才知道）。同一个请求第一次补模型/账号时计入分钟分布和并发快照。
pub fn annotate(id: u64, model: Option<&str>, account: Option<&str>, meta: Option<AccountMeta>) {
    let now = now_secs();
    let Ok(mut inner) = tracker().inner.lock() else { return };
    let model = model.filter(|m| !m.is_empty()).map(|m| clip(m, 80));
    let account = account.filter(|a| !a.is_empty()).map(str::to_string);
    let Some(entry) = inner.entries.get(&id) else { return };
    let new_model = model.clone().filter(|_| entry.model.is_none());
    let new_account = account.clone().filter(|_| entry.account.is_none());
    let kind = entry.kind;
    if let Some(a) = &new_account {
        inner.prune_recent();
        if let Some(r) = inner.recent.iter_mut().rev().find(|r| r.id == id) {
            r.account = Some(a.clone());
        }
    }
    let conc_account = new_account.as_ref().map(|a| {
        inner.active().filter(|e| e.account.as_deref() == Some(a.as_str())).count() as u32 + 1
    });
    let starts_account = new_account
        .as_ref()
        .map(|a| inner.recent.iter().filter(|r| r.account.as_deref() == Some(a.as_str())).count() as u32);
    let conc_model = new_model.as_ref().map(|m| {
        inner.active().filter(|e| e.model.as_deref() == Some(m.as_str())).count() as u32 + 1
    });
    let Some(entry) = inner.entries.get_mut(&id) else { return };
    if model.is_some() {
        entry.model = model;
    }
    if account.is_some() {
        entry.account = account;
    }
    if meta.is_some() {
        entry.meta = meta;
    }
    if conc_account.is_some() {
        entry.conc_account = conc_account;
        entry.starts_60s_account = starts_account;
    }
    if conc_model.is_some() {
        entry.conc_model = conc_model;
    }
    if kind == Kind::WsConn {
        return;
    }
    let minute = inner.minute(now);
    if let Some(m) = new_model {
        *minute.by_model.entry(m).or_default() += 1;
    }
    if let Some(a) = new_account {
        *minute.by_account.entry(a).or_default() += 1;
    }
}

/// 记一次上游拒绝/报错：计入分钟统计，并挂到对应请求（`id`）的日志上。
pub fn note_error(id: Option<u64>, code: &str, message: Option<&str>) {
    let fallback_source = current_tag().map(|t| t.source);
    let now = now_secs();
    let code = clip(code, 60);
    if let Ok(mut inner) = tracker().inner.lock() {
        let mut source = fallback_source;
        if let Some(entry) = id.and_then(|id| inner.entries.get_mut(&id)) {
            source = Some(entry.tag.source.clone());
            if entry.errors.len() < 8 {
                entry.errors.push(ErrorNote {
                    code: code.clone(),
                    message: message.map(|m| clip(m, 300)),
                    at_ms: ms(entry.started.elapsed()),
                });
            }
        }
        let minute = inner.minute(now);
        *minute.errors.entry(code).or_default() += 1;
        if let Some(source) = source {
            *minute.errors_by_source.entry(source).or_default() += 1;
        }
    }
}

/// 在当前上下文（HTTP 请求或 WS 当前轮次）上记错误。
pub fn record_error(code: &str, message: Option<&str>) {
    note_error(current_entry_id(), code, message);
}

fn with_entry(id: u64, f: impl FnOnce(&mut Entry)) {
    if let Ok(mut inner) = tracker().inner.lock() {
        if let Some(entry) = inner.entries.get_mut(&id) {
            f(entry);
        }
    }
}

pub fn set_status(id: u64, status: u16) {
    with_entry(id, |e| e.status = Some(status));
}

pub fn set_end(id: u64, end: &'static str) {
    with_entry(id, |e| {
        if e.end.is_none() {
            e.end = Some(end);
        }
    });
}

pub fn mark_first_byte(id: u64) {
    with_entry(id, |e| {
        if e.first_byte_ms.is_none() {
            e.first_byte_ms = Some(ms(e.started.elapsed()));
        }
    });
}

pub fn set_upstream(id: u64, key: &str, value: &str) {
    with_entry(id, |e| {
        e.upstream.insert(key.to_string(), Value::String(clip(value, 200)));
    });
}

/// 请求头里没有会话 id 时，用请求体的 `prompt_cache_key`（Codex 的 conversation_id）补上。
pub fn set_session(id: u64, session: &str) {
    if session.is_empty() {
        return;
    }
    with_entry(id, |e| {
        if e.tag.session.is_none() {
            e.tag.session = Some(clip(session, 64));
        }
    });
}

pub fn session_current(session: &str) {
    if let Some(id) = current_entry_id() {
        set_session(id, session);
    }
}

/// 给当前请求记一个附加信息（如代理内部重试结果）。
pub fn note_current(key: &str, value: &str) {
    if let Some(id) = current_entry_id() {
        set_upstream(id, key, value);
    }
}

/// 代理内部看到的上游拒绝（之后可能被重试/切号掩盖，客户端看不到）：从响应体里取错误码和原文。
pub fn note_upstream_reject(stage: &str, status: u16, body: &[u8]) {
    let text = String::from_utf8_lossy(body);
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    let err = parsed.as_ref().and_then(|v| v.get("error").or_else(|| v.get("detail")));
    let code = err
        .and_then(|e| e.get("code").or_else(|| e.get("type")))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| json_string_after(&text, "\"code\":"))
        .unwrap_or_else(|| format!("upstream_http_{}", status));
    let message = err
        .and_then(|e| e.get("message").and_then(Value::as_str).or_else(|| e.as_str()))
        .map(str::to_string)
        .unwrap_or_else(|| clip(&text, 200));
    record_error(&code, Some(&format!("[{} {}] {}", stage, status, message)));
}

/// 错误响应（状态码 >= 400）的第一段响应体，补进该请求错误的原文。
pub fn set_error_body(id: u64, chunk: &[u8]) {
    let text = String::from_utf8_lossy(chunk);
    with_entry(id, |e| {
        if let Some(last) = e.errors.iter_mut().rev().find(|n| n.code.starts_with("http_")) {
            if last.message.is_none() {
                last.message = Some(clip(&text, 300));
            }
        }
    });
}

/// 写一条独立事件（握手失败、重试等），自动带上当前来源。
pub fn log_note(kind: &str, fields: Value) {
    let tag = current_tag();
    let mut v = json!({
        "type": kind,
        "ts": wall(Local::now()),
        "source": tag.as_ref().map(|t| t.source.clone()),
        "client": tag.as_ref().map(|t| t.client.clone()),
        "session": tag.and_then(|t| t.session),
    });
    if let (Some(obj), Value::Object(extra)) = (v.as_object_mut(), fields) {
        obj.extend(extra);
    }
    log_event(v);
}

/// SSE 响应体片段：抓错误事件和完成事件（片段可能被切开，尽力而为）。
pub fn sniff_sse(id: u64, chunk: &[u8]) {
    let Ok(text) = std::str::from_utf8(chunk) else { return };
    if text.contains("response.completed") {
        set_end(id, "completed");
    }
    let failed = text.contains("response.failed");
    if failed || text.contains("\"type\":\"error\"") || text.contains("event: error") {
        let code = json_string_after(text, "\"code\":").unwrap_or_else(|| "stream_error".into());
        let message = json_string_after(text, "\"message\":");
        note_error(Some(id), &code, message.as_deref());
        set_end(id, if failed { "failed" } else { "error" });
    } else if text.contains("response.incomplete") {
        set_end(id, "incomplete");
    }
}

fn json_string_after(text: &str, key: &str) -> Option<String> {
    let start = text.find(key)? + key.len();
    let rest = text[start..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
        if out.len() > 300 {
            break;
        }
    }
    Some(out)
}

// ── 任务上下文：HTTP 在请求所在任务里，WS 在桥接任务里 ──

#[derive(Clone)]
struct ReqCtx {
    tag: Tag,
    http_id: Option<u64>,
}

struct WsCtx {
    tag: Tag,
    account: Option<String>,
    meta: Option<AccountMeta>,
    turn: RefCell<Option<Guard>>,
    waiting_first_frame: Cell<bool>,
    conn: Guard,
}

tokio::task_local! {
    static REQ: ReqCtx;
    static WS: WsCtx;
}

pub async fn with_request<F: std::future::Future>(tag: Tag, http_id: Option<u64>, fut: F) -> F::Output {
    REQ.scope(ReqCtx { tag, http_id }, fut).await
}

pub fn current_tag() -> Option<Tag> {
    REQ.try_with(|c| c.tag.clone())
        .ok()
        .or_else(|| WS.try_with(|c| c.tag.clone()).ok())
}

fn current_entry_id() -> Option<u64> {
    if let Ok(Some(id)) = REQ.try_with(|c| c.http_id) {
        return Some(id);
    }
    WS.try_with(|c| c.turn.borrow().as_ref().map(Guard::id)).ok().flatten()
}

/// HTTP 选好账号、知道模型后调用（在请求自身的任务里）。
pub fn annotate_current(model: Option<&str>, account: Option<&str>, meta: Option<AccountMeta>) {
    if let Ok(Some(id)) = REQ.try_with(|c| c.http_id) {
        annotate(id, model, account, meta);
    }
}

/// 在 WS 桥接任务里跑 `fut`；连接计数随作用域结束。
pub async fn ws_scope<F: std::future::Future>(
    tag: Tag,
    path: &str,
    account: Option<String>,
    meta: Option<AccountMeta>,
    fut: F,
) -> F::Output {
    let conn = begin(Kind::WsConn, tag.clone(), path);
    annotate(conn.id(), None, account.as_deref(), meta.clone());
    let ctx = WsCtx {
        tag,
        account,
        meta,
        turn: RefCell::new(None),
        waiting_first_frame: Cell::new(false),
        conn,
    };
    WS.scope(ctx, fut).await
}

/// client 发出 `response.create`：开始一轮（上一轮没收尾就先记为被新一轮顶掉）。
pub fn ws_turn_begin(model: Option<&str>, session: Option<&str>) {
    let _ = WS.try_with(|c| {
        if let Some(previous) = c.turn.borrow_mut().take() {
            set_end(previous.id(), "superseded");
        }
        let guard = begin_in(Kind::WsTurn, c.tag.clone(), "ws", Some(c.conn.id()));
        annotate(guard.id(), model, c.account.as_deref(), c.meta.clone());
        if let Some(session) = session {
            set_session(guard.id(), session);
            set_session(c.conn.id(), session);
        }
        *c.turn.borrow_mut() = Some(guard);
        c.waiting_first_frame.set(true);
    });
}

/// 上游发来一帧文本：记首帧耗时、错误码，遇到结束事件就收尾这一轮。
pub fn ws_upstream_text(text: &str) {
    let _ = WS.try_with(|c| {
        let Some(id) = c.turn.borrow().as_ref().map(Guard::id) else { return };
        if c.waiting_first_frame.replace(false) {
            mark_first_byte(id);
        }
        if let Some((code, message)) = ws_error(text) {
            note_error(Some(id), &code, message.as_deref());
        }
        if let Some(end) = ws_frame_end(text) {
            set_end(id, end);
            let done = c.turn.borrow_mut().take();
            drop(done);
        }
    });
}

/// WS 文本帧表示的一轮结束方式。只看字段，不整段解析。
pub fn ws_frame_end(text: &str) -> Option<&'static str> {
    if text.contains("\"response.completed\"") {
        Some("completed")
    } else if text.contains("\"response.failed\"") {
        Some("failed")
    } else if text.contains("\"response.incomplete\"") {
        Some("incomplete")
    } else if text.contains("\"type\":\"error\"") {
        Some("error")
    } else {
        None
    }
}

/// 上游 WS 错误帧（`error` / `response.failed`）里的错误码和原文。
pub fn ws_error(text: &str) -> Option<(String, Option<String>)> {
    if !(text.contains("\"type\":\"error\"") || text.contains("\"response.failed\"")) {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    let err = match v.get("type").and_then(Value::as_str)? {
        "error" => v.get("error").filter(|e| e.is_object()).unwrap_or(&v),
        "response.failed" => v.get("response")?.get("error")?,
        _ => return None,
    };
    let code = err
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| err.get("type").and_then(Value::as_str))
        .unwrap_or("unknown_error");
    let message = err.get("message").and_then(Value::as_str).map(|m| clip(m, 300));
    Some((code.to_string(), message))
}

/// `response.create` 帧里的模型和 `prompt_cache_key`（新旧两种形态）。
pub fn ws_create_info(text: &str) -> Option<(String, Option<String>)> {
    if !text.contains("response.create") {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("response.create") {
        return None;
    }
    let field = |name: &str| {
        v.get(name)
            .or_else(|| v.get("response").and_then(|r| r.get(name)))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    Some((field("model").unwrap_or_default(), field("prompt_cache_key")))
}

// ── 来源与客户端识别 ──

pub fn tag_for(ip: IpAddr, headers: &hyper::HeaderMap, labels: &HashMap<String, String>) -> Tag {
    let ip_text = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(|v4| v4.to_string()).unwrap_or_else(|| v6.to_string()),
        IpAddr::V4(v4) => v4.to_string(),
    };
    let source = labels.get(&ip_text).cloned().unwrap_or_else(|| {
        if ip.is_loopback() || ip_text == "127.0.0.1" { "本机".to_string() } else { ip_text.clone() }
    });
    let session = ["x-pod-worker-route", "session_id", "session-id", "conversation_id", "x-session-id", "thread_id"]
        .iter()
        .find_map(|name| header(headers, name))
        .map(|v| clip(v, 64));
    Tag { source, client: client_label(headers), session }
}

fn header<'a>(headers: &'a hyper::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|v| !v.is_empty())
}

fn client_label(headers: &hyper::HeaderMap) -> String {
    if let Some(name) = header(headers, "x-codex-switcher-client") {
        return name.chars().take(40).collect();
    }
    if header(headers, "x-pod-worker-route").is_some() {
        return "pod-worker".to_string();
    }
    if let Some(originator) = header(headers, "originator") {
        return originator.chars().take(40).collect();
    }
    let ua = header(headers, "user-agent").unwrap_or("");
    let lower = ua.to_ascii_lowercase();
    let label = if lower.starts_with("codex_cli_rs") || lower.starts_with("codex_exec") || lower.starts_with("codex ") {
        ua.split('/').next().unwrap_or(ua)
    } else if lower.contains("python") || lower.starts_with("openai/python") {
        "Python"
    } else if lower.contains("node") || lower.starts_with("openai/js") {
        "Node"
    } else if lower.starts_with("curl") {
        "curl"
    } else if ua.is_empty() {
        "未知"
    } else {
        ua.split(['/', ' ']).next().unwrap_or(ua)
    };
    label.chars().take(40).collect()
}

// ── 快照 ──

fn add(map: &mut BTreeMap<String, u32>, key: &str, n: u32) {
    *map.entry(key.to_string()).or_default() += n;
}

fn named(account: &str, names: &HashMap<String, String>) -> String {
    names.get(account).cloned().unwrap_or_else(|| account.chars().take(8).collect())
}

fn sorted(map: BTreeMap<String, u32>) -> Value {
    let mut pairs: Vec<_> = map.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Value::Array(pairs.into_iter().map(|(k, v)| json!({"key": k, "count": v})).collect())
}

fn window(minutes: &VecDeque<Minute>, now_minute: i64, span: i64, names: &HashMap<String, String>) -> Value {
    let from = now_minute - (span - 1) * 60;
    let mut started = 0u32;
    let mut finished = 0u32;
    let mut duration_ms = 0u64;
    let mut peak = 0u32;
    let mut by_source = BTreeMap::new();
    let mut by_model = BTreeMap::new();
    let mut by_account = BTreeMap::new();
    let mut peak_by_source: BTreeMap<String, u32> = BTreeMap::new();
    let mut errors = BTreeMap::new();
    let mut errors_by_source = BTreeMap::new();
    for m in minutes.iter().filter(|m| m.minute >= from) {
        started += m.started;
        finished += m.finished;
        duration_ms += m.duration_ms;
        peak = peak.max(m.peak);
        for (k, v) in &m.by_source { add(&mut by_source, k, *v); }
        for (k, v) in &m.by_model { add(&mut by_model, k, *v); }
        for (k, v) in &m.by_account { add(&mut by_account, &named(k, names), *v); }
        for (k, v) in &m.peak_by_source {
            let slot = peak_by_source.entry(k.clone()).or_default();
            *slot = (*slot).max(*v);
        }
        for (k, v) in &m.errors { add(&mut errors, k, *v); }
        for (k, v) in &m.errors_by_source { add(&mut errors_by_source, k, *v); }
    }
    json!({
        "minutes": span,
        "started": started,
        "per_minute": (started as f64 / span as f64 * 10.0).round() / 10.0,
        "finished": finished,
        "avg_duration_s": if finished > 0 { (duration_ms as f64 / finished as f64 / 100.0).round() / 10.0 } else { 0.0 },
        "peak": peak,
        "errors_total": errors.values().sum::<u32>(),
        "by_source": sorted(by_source),
        "by_model": sorted(by_model),
        "by_account": sorted(by_account),
        "peak_by_source": sorted(peak_by_source),
        "errors": sorted(errors),
        "errors_by_source": sorted(errors_by_source),
    })
}

/// `names`：账号 id → 显示名。
pub fn snapshot(names: &HashMap<String, String>) -> Value {
    let now = now_secs();
    let now_minute = now - now.rem_euclid(60);
    let Ok(inner) = tracker().inner.lock() else {
        return json!({"error": "lock unavailable"});
    };
    let mut by_source = BTreeMap::new();
    let mut by_client = BTreeMap::new();
    let mut by_model = BTreeMap::new();
    let mut by_account = BTreeMap::new();
    let mut by_kind = BTreeMap::new();
    let mut ws_by_source = BTreeMap::new();
    let mut ws_connections = 0u32;
    let mut active = Vec::new();
    for e in inner.entries.values() {
        if e.kind == Kind::WsConn {
            ws_connections += 1;
            add(&mut ws_by_source, &e.tag.source, 1);
            continue;
        }
        add(&mut by_source, &e.tag.source, 1);
        add(&mut by_client, &format!("{} · {}", e.tag.source, e.tag.client), 1);
        add(&mut by_model, e.model.as_deref().unwrap_or("未知"), 1);
        add(&mut by_account, &e.account.as_deref().map(|a| named(a, names)).unwrap_or_else(|| "未选号".into()), 1);
        add(&mut by_kind, e.kind.label(), 1);
        active.push(e);
    }
    active.sort_by_key(|e| e.started_at);
    let active_total = active.len();
    let list: Vec<Value> = active
        .iter()
        .take(ACTIVE_LIST_LIMIT)
        .map(|e| {
            json!({
                "kind": e.kind.label(),
                "source": e.tag.source,
                "client": e.tag.client,
                "model": e.model,
                "account": e.account.as_deref().map(|a| named(a, names)),
                "path": e.path,
                "age_s": e.started.elapsed().as_secs(),
            })
        })
        .collect();
    let series: Vec<Value> = inner
        .minutes
        .iter()
        .filter(|m| m.minute >= now_minute - 59 * 60)
        .map(|m| {
            json!({
                "minute": m.minute,
                "started": m.started,
                "peak": m.peak,
                "errors": m.errors.values().sum::<u32>(),
                "by_source": m.by_source,
            })
        })
        .collect();
    json!({
        "generated_at": now,
        "active": {
            "total": active_total,
            "by_source": sorted(by_source),
            "by_client": sorted(by_client),
            "by_model": sorted(by_model),
            "by_account": sorted(by_account),
            "by_kind": sorted(by_kind),
            "oldest_age_s": active.first().map(|e| e.started.elapsed().as_secs()).unwrap_or(0),
            "list": list,
        },
        "ws_connections": {"total": ws_connections, "by_source": sorted(ws_by_source)},
        "limit_queued": crate::account_limit::queued_total(),
        "windows": {
            "5m": window(&inner.minutes, now_minute, 5, names),
            "15m": window(&inner.minutes, now_minute, 15, names),
            "60m": window(&inner.minutes, now_minute, 60, names),
        },
        "series": series,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(source: &str) -> Tag {
        Tag { source: source.into(), client: "test".into(), session: None }
    }

    #[test]
    fn guard_counts_peak_and_finishes() {
        let a = begin(Kind::Http, tag("t-peak"), "/v1/responses");
        let b = begin(Kind::Http, tag("t-peak"), "/v1/responses");
        annotate(a.id(), Some("gpt-test"), Some("acct-1"), None);
        let snap = snapshot(&HashMap::new());
        let active = snap["active"]["list"].as_array().unwrap();
        assert!(active.iter().filter(|e| e["source"] == "t-peak").count() >= 2);
        assert!(snap["windows"]["5m"]["peak"].as_u64().unwrap() >= 2);
        drop(a);
        drop(b);
        let snap = snapshot(&HashMap::new());
        assert!(snap["active"]["list"].as_array().unwrap().iter().all(|e| e["source"] != "t-peak"));
    }

    #[test]
    fn entry_line_has_load_context() {
        let a = begin(Kind::Http, tag("t-line"), "/v1/responses");
        let b = begin(Kind::Http, tag("t-line"), "/v1/responses");
        let meta = AccountMeta { name: "n".into(), plan: Some("plus".into()), five_hour_left: Some(40.0), weekly_left: None };
        annotate(b.id(), Some("gpt-line"), Some("acct-line"), Some(meta));
        sniff_sse(b.id(), br#"event: response.failed
data: {"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}"#);
        let line = {
            let inner = tracker().inner.lock().unwrap();
            entry_line(b.id(), inner.entries.get(&b.id()).unwrap())
        };
        assert!(line["conc_source"].as_u64().unwrap() >= 2);
        assert_eq!(line["conc_account"], 1);
        assert_eq!(line["plan"], "plus");
        assert_eq!(line["ok"], false);
        assert_eq!(line["end"], "failed");
        assert_eq!(line["errors"][0]["code"], "server_is_overloaded");
        assert_eq!(line["errors"][0]["msg"], "busy");
        drop(a);
        drop(b);
    }

    #[test]
    fn ws_conn_is_not_a_request() {
        let conn = begin(Kind::WsConn, tag("t-ws"), "ws");
        let snap = snapshot(&HashMap::new());
        assert!(snap["active"]["list"].as_array().unwrap().iter().all(|e| e["source"] != "t-ws"));
        assert!(snap["ws_connections"]["total"].as_u64().unwrap() >= 1);
        drop(conn);
    }

    #[test]
    fn create_model_both_shapes() {
        assert_eq!(ws_create_info(r#"{"type":"response.create","model":"gpt-x","prompt_cache_key":"c1"}"#), Some(("gpt-x".into(), Some("c1".into()))));
        assert_eq!(ws_create_info(r#"{"type":"response.create","response":{"model":"gpt-y"}}"#), Some(("gpt-y".into(), None)));
        assert_eq!(ws_create_info(r#"{"type":"session.update"}"#), None);
        assert_eq!(ws_frame_end(r#"{"type":"response.completed","response":{}}"#), Some("completed"));
        assert_eq!(ws_frame_end(r#"{"type":"error","error":{"code":"server_is_overloaded"}}"#), Some("error"));
        assert_eq!(ws_frame_end(r#"{"type":"response.output_text.delta"}"#), None);
        assert_eq!(ws_error(r#"{"type":"error","error":{"code":"server_is_overloaded","message":"busy"}}"#), Some(("server_is_overloaded".into(), Some("busy".into()))));
        assert_eq!(ws_error(r#"{"type":"error","code":"turn_rate_limit_exceeded","message":"x"}"#).map(|e| e.0).as_deref(), Some("turn_rate_limit_exceeded"));
        assert_eq!(ws_error(r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded"}}}"#).map(|e| e.0).as_deref(), Some("rate_limit_exceeded"));
        assert_eq!(ws_error(r#"{"type":"response.completed"}"#), None);
        assert_eq!(json_string_after(r#"data: {"error":{"code":"server_is_overloaded","message":"Our servers \"are\" busy"}}"#, "\"message\":").as_deref(), Some(r#"Our servers "are" busy"#));
    }

    #[test]
    fn client_labels() {
        let mut h = hyper::HeaderMap::new();
        h.insert("user-agent", "python-httpx/0.28.1".parse().unwrap());
        assert_eq!(client_label(&h), "Python");
        h.insert("originator", "Codex Desktop".parse().unwrap());
        assert_eq!(client_label(&h), "Codex Desktop");
        let mut pod = hyper::HeaderMap::new();
        pod.insert("x-pod-worker-route", "route-1".parse().unwrap());
        pod.insert("user-agent", "python-httpx/0.28.1".parse().unwrap());
        assert_eq!(client_label(&pod), "pod-worker");
        assert_eq!(tag_for("127.0.0.1".parse().unwrap(), &pod, &HashMap::new()).session.as_deref(), Some("route-1"));
        h.insert("x-codex-switcher-client", "pod-worker".parse().unwrap());
        assert_eq!(client_label(&h), "pod-worker");
        let labels = HashMap::from([("192.168.2.29".to_string(), "3090".to_string())]);
        let t = tag_for("192.168.2.29".parse().unwrap(), &h, &labels);
        assert_eq!(t.source, "3090");
        assert_eq!(tag_for("127.0.0.1".parse().unwrap(), &h, &labels).source, "本机");
    }
}

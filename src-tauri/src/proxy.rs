//! Codex Switcher - 本地 HTTP/WebSocket 代理服务器
//!
//! 透明代理：拦截 Codex CLI/App 请求，动态注入当前账号 Token 并转发。
//! HTTP: Header 转发逻辑与官方 responses-api-proxy 一致
//! WebSocket: 双向桥接，支持 Codex App 的 WebSocket 通信
//!
//! 功能：SSE 流式转发 | WebSocket 透传 | 429 自动切号 | 封号检测 | 评分选号

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use reqwest::Client;
use tauri::Emitter;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite;
use tungstenite::client::IntoClientRequest;

use crate::account::{AccountKind, AccountStore};
use crate::session_affinity::SessionAffinity;
use crate::session_routes::SessionRoutesStore;
use crate::tool_previews;
use crate::sse_watchdog::{wrap_with_sse_watchdog, SseStreamDiagnostic};
use crate::switch_log::{SwitchLogger, SwitchReason};
use crate::token_tracker::TokenTracker;
use crate::turn_state::TurnStateMonitor;
pub use crate::turn_state::TurnStateStatus;

mod image_proxy;
mod pinned_text;

// The local WS → HTTP bridge already processed the frame with its handshake ID.
// Strip this marker before routing. Never add a chat ID to the forwarded body.
const PREVIEWS_CHECKED: &str = "x-switcher-previews-checked";
const CHATGPT_ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";
const ACCOUNT_ROUTING_OVERRIDE_HEADER: &str = "x-openai-account-routing-override";
const DEFAULT_RISK_ROUTING_OVERRIDE: &str = "us_cr";

/// 上游响应中的账号/组织/安装身份与会话 Cookie 头，不能随响应下发给下游客户端，
/// 防止多账号池化切换时泄露上游账号身份或污染客户端 Cookie。
/// 保留 `x-codex-turn-state` 及额度头（`x-codex-primary-*` / `x-codex-plan-type` 等）。
pub(crate) fn is_private_upstream_response_header(name: &str) -> bool {
    let name = name.trim();
    [
        "chatgpt-account-id",
        "chatgpt-organization-id",
        "chatgpt-org-id",
        "chatgpt-project-id",
        "openai-organization",
        "openai-project",
        "x-openai-organization",
        "x-openai-project",
        "x-codex-installation-id",
        "x-codex-turn-metadata",
        "x-openai-account-routing-override",
        "set-cookie",
    ]
    .iter()
    .any(|private| name.eq_ignore_ascii_case(private))
}

/// 待注入的切号通知消息
static PENDING_INJECT_MSG: std::sync::LazyLock<Mutex<Option<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// client 模式下，per-account 的 token 短期缓存（避免每次请求都 round-trip Server）
struct RemoteTokenCacheEntry {
    token: String,
    is_chatgpt: bool,
    at: std::time::Instant,
}

const REMOTE_TOKEN_CACHE_TTL_SECS: u64 = 30;

static REMOTE_TOKEN_CACHE: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, RemoteTokenCacheEntry>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

#[derive(Clone)]
struct RemoteAntigravityTokenCacheEntry {
    access_token: String,
    project_id: String,
    expires_at: chrono::DateTime<Utc>,
}

static REMOTE_ANTIGRAVITY_TOKEN_CACHE: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, RemoteAntigravityTokenCacheEntry>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn remote_antigravity_token_cache_get(id: &str) -> Option<RemoteAntigravityTokenCacheEntry> {
    let cache = REMOTE_ANTIGRAVITY_TOKEN_CACHE.lock().ok()?;
    let entry = cache.get(id)?;
    (entry.expires_at > Utc::now() + chrono::Duration::minutes(5)).then(|| entry.clone())
}

fn remote_antigravity_token_cache_put(id: &str, entry: RemoteAntigravityTokenCacheEntry) {
    if let Ok(mut cache) = REMOTE_ANTIGRAVITY_TOKEN_CACHE.lock() {
        cache.insert(id.to_string(), entry);
    }
}

fn remote_antigravity_token_cache_remove(id: &str) {
    if let Ok(mut cache) = REMOTE_ANTIGRAVITY_TOKEN_CACHE.lock() {
        cache.remove(id);
    }
}

fn remote_token_cache_get(id: &str) -> Option<(String, bool)> {
    let g = REMOTE_TOKEN_CACHE.lock().ok()?;
    let e = g.get(id)?;
    if e.at.elapsed() < std::time::Duration::from_secs(REMOTE_TOKEN_CACHE_TTL_SECS) {
        Some((e.token.clone(), e.is_chatgpt))
    } else {
        None
    }
}

fn remote_token_cache_put(id: &str, token: &str, is_chatgpt: bool) {
    if let Ok(mut g) = REMOTE_TOKEN_CACHE.lock() {
        g.insert(
            id.to_string(),
            RemoteTokenCacheEntry {
                token: token.to_string(),
                is_chatgpt,
                at: std::time::Instant::now(),
            },
        );
    }
}

/// 401 静默刷新的统一返回。
enum SilentRefreshOutcome {
    /// 拿到新 access_token，调用方应用它重试上游
    Refreshed(String),
    /// auth0 拒绝（RT 已轮换 / 用户登出 / 切号到别处）→ 调用方应该切号
    LoggedOut,
    /// 其他错误（网络抖动等），调用方按原路径返回 401
    OtherError(String),
    /// 当前账号根本没 refresh_token，没法刷
    NoRefreshToken,
}

/// 按 remote_mode 决定刷新路径：
/// - **client / solo**：先尝试问 Server 拿 fresh token（Server 是 RT 轮换的权威），
///   Server 不可达再降级本地 oauth refresh
/// - **off / server**：直接本地 oauth refresh
///
/// 成功后：apply 到 store + 写盘 + 写 ~/.codex/auth.json，把 RT 竞态窗口压到几毫秒。
async fn silent_refresh_current(state: &ProxyState) -> SilentRefreshOutcome {
    let (current_id, remote_mode, primary, fallback, secret) = {
        let store = match state.store.lock() {
            Ok(s) => s,
            Err(_) => return SilentRefreshOutcome::OtherError("store lock 失败".into()),
        };
        let Some(cid) = store.current.clone() else {
            return SilentRefreshOutcome::NoRefreshToken;
        };
        (
            cid,
            store.settings.remote_mode.clone(),
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
            store.settings.remote_shared_secret.clone(),
        )
    };

    // 1) 优先走 Server（client/solo 模式）
    if matches!(remote_mode.as_str(), "client" | "solo") && !secret.is_empty() {
        match crate::remote_client::resolve_base_url(&primary, &fallback).await {
            Ok(base) => {
                // 401 不能只 GET 旧 token：Server 可能还没把刚轮换的 token
                // 写回到它的缓存。本机必须走 Server 的单刷新者端点，由 Server
                // 在账号锁内重新读取/轮换 RT，并把最新 auth_json 返回。
                match crate::remote_client::refresh_token_now(&base, &secret, &current_id).await {
                    Ok(t) => {
                        // 把 Server 的 auth_json 应用到本机 store + 写盘 auth.json
                        let token_str = AccountStore::extract_access_token(&t.auth_json);
                        if let Ok(mut store) = state.store.lock() {
                            store.sync_account_from_auth_json(&current_id, t.auth_json.clone());
                            let _ = store.save();
                        }
                        // 走 anchor-guarded 路径，anchor 设置时跳过非 anchor 账号的写盘
                        write_codex_auth_respecting_anchor(state, &current_id, &t.auth_json);
                        invalidate_remote_token_cache();
                        if let Some(tok) = token_str {
                            println!("[Proxy] 通过 Server 刷新成功（{}），重试请求", remote_mode);
                            return SilentRefreshOutcome::Refreshed(tok);
                        }
                    }
                    Err(e) => {
                        eprintln!(
                            "[Proxy] Server fetch_token 失败 ({})：{}，降级本地 refresh",
                            remote_mode, e
                        );
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "[Proxy] Server 不可达 ({})：{}，降级本地 refresh",
                    remote_mode, e
                );
            }
        }
    }

    // 2) 本地 oauth refresh（**仅** off/server 模式；client/solo 走不到这里）
    //
    // 协议：client/solo 把 rt 权威完全交给 Server。哪怕 Server 抖了一下也不能本机偷偷
    // rotate —— 一旦 rotate，Server 那边的 rt 会立刻被 OpenAI 标 reused 而死号。
    // 让 codex 收个 401 走自己的重试链路，比赌"这一次本机刷成功就好"安全得多。
    if matches!(remote_mode.as_str(), "client" | "solo") {
        return SilentRefreshOutcome::OtherError(
            "client/solo 模式禁止本机 rt 刷新；Server 不可达，跳过本机降级".into(),
        );
    }

    match crate::oauth::refresh_access_token_locked_fresh(&state.store, &current_id).await {
        Ok(new_tokens) => {
            // apply 到 store
            let updated_auth = if let Ok(mut store) = state.store.lock() {
                if let Some(acc) = store.accounts.get_mut(&current_id) {
                    AccountStore::apply_refreshed_tokens(
                        acc,
                        new_tokens.access_token.clone(),
                        new_tokens.refresh_token.clone(),
                        new_tokens.id_token.clone(),
                        new_tokens.expires_in,
                    );
                    let auth = acc.auth_json.clone();
                    let _ = store.save();
                    Some(auth)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(auth) = updated_auth {
                // anchor 设置时跳过非 anchor 账号的写盘
                write_codex_auth_respecting_anchor(state, &current_id, &auth);
            }
            SilentRefreshOutcome::Refreshed(new_tokens.access_token)
        }
        Err(e) => {
            let lower = e.to_lowercase();
            // 「session 结束 / rt 被作废」= 刷新也救不回，必须重新登录 → 当 LoggedOut(需重登)。
            // 注意 refresh_token_reused 不在此列：那是瞬时轮换冲突，归 OtherError 自愈。
            if lower.contains("logged out")
                || lower.contains("invalid_grant")
                || lower.contains("signed in to another account")
                || lower.contains("refresh_token_invalidated")
                || lower.contains("refresh_token_expired")
                || lower.contains("session has ended")
                || lower.contains("session_expired")
                || lower.contains("please log in again")
                || lower.contains("please sign in again")
            {
                SilentRefreshOutcome::LoggedOut
            } else {
                SilentRefreshOutcome::OtherError(e)
            }
        }
    }
}

/// 切号或账号变化时手动失效（被 perform_switch 调用）
pub fn invalidate_remote_token_cache() {
    if let Ok(mut g) = REMOTE_TOKEN_CACHE.lock() {
        g.clear();
    }
}

/// ChatGPT OAuth 登录用的上游（免费/Plus/Team 账号）
const CHATGPT_HOST: &str = "chatgpt.com";
const CHATGPT_ORIGIN: &str = "https://chatgpt.com/backend-api/codex";

/// API key 用的上游
const API_HOST: &str = "api.openai.com";
const API_ORIGIN: &str = "https://api.openai.com";
const MAX_429_RETRIES: usize = 5;

/// 统一的响应 Body 类型：支持 Full（错误/小响应）和 Stream（SSE 流式）。
/// 用 UnsyncBoxBody 而非 BoxBody —— hyper 的 service 单 task 处理一个连接，不要求 Sync；
/// reqwest 的 bytes_stream 也不保证 Sync，强求 Sync 会触发 trait bound 错误。
type ProxyBody = UnsyncBoxBody<Bytes, String>;

/// 代理运行指标（与 AppState 共享）
pub struct ProxyStats {
    pub total_requests: AtomicU64,
    pub auto_switches: AtomicU64,
    pub turn_state: Arc<TurnStateMonitor>,
}

impl Default for ProxyStats {
    fn default() -> Self {
        Self {
            total_requests: AtomicU64::new(0),
            auto_switches: AtomicU64::new(0),
            turn_state: Arc::new(TurnStateMonitor::new()),
        }
    }
}

/// 代理运行时共享状态
struct ProxyState {
    store: Arc<Mutex<AccountStore>>,
    client: Client,
    // Isolate ChatGPT HTTP (including large image uploads) from the HTTP/2 pool.
    chatgpt_http_client: Client,
    /// Per-egress-node HTTP/1.1 client cache (keyed by proxy URL `socks5h://127.0.0.1:<port>`).
    account_proxy_clients: Mutex<std::collections::HashMap<String, Client>>,
    /// Native Antigravity keeps one HTTP/1.1 connection pool per Google identity.
    antigravity_clients: Mutex<std::collections::HashMap<String, Client>>,
    app_handle: tauri::AppHandle,
    switching: AtomicBool,
    stats: Arc<ProxyStats>,
    tracker: Arc<TokenTracker>,
    /// 切号时通知 WebSocket 断开
    ws_disconnect: Arc<tokio::sync::Notify>,
    switch_logger: Arc<SwitchLogger>,
    session_affinity: Arc<SessionAffinity>,
    /// 用户级硬路由：session_id → account 强绑定
    session_routes: Arc<Mutex<SessionRoutesStore>>,
    /// 429 冷却：account_id → 冷却到期的 epoch 秒。撞 429 的号在此之前不再被选中，
    /// 避免「5min 额度刷新把 cached 5h 重置回 99% → 立刻又被选中 → 又 429」的来回切号风暴
    /// （cached 5h% 不反映某些模型的真实限额，所以不能只信它）。
    quota_cooldown: Arc<Mutex<std::collections::HashMap<String, i64>>>,
    /// Image limits never change text quota, current, affinity, or auth.json.
    image_limits: Mutex<image_proxy::ImageLimits>,
    /// 本进程实际监听端口。debug 可通过环境变量覆盖，不写入用户设置。
    listen_port: u16,
}

/// Release serialization even when the client disconnects and drops the request
/// future while it is awaiting remote arbitration or an upstream response.
struct SwitchGuard<'a>(&'a AtomicBool);

impl<'a> SwitchGuard<'a> {
    fn try_acquire(switching: &'a AtomicBool) -> Option<Self> {
        switching
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self(switching))
    }

    async fn wait_until_idle(switching: &AtomicBool, timeout: std::time::Duration) -> bool {
        tokio::time::timeout(timeout, async {
            while switching.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }
}

impl Drop for SwitchGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

const QUOTA_SWITCH_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const REMOTE_SWITCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

static ACTIVE_PROXY_STATE: std::sync::LazyLock<Mutex<Option<std::sync::Weak<ProxyState>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

pub(crate) fn image_quota_snapshot() -> serde_json::Value {
    let state = ACTIVE_PROXY_STATE.lock().ok().and_then(|guard| guard.as_ref()?.upgrade());
    state.and_then(|state| state.image_limits.lock().ok().map(|limits| limits.snapshot(Utc::now().timestamp())))
        .unwrap_or_else(|| image_proxy::ImageLimits::load().snapshot(Utc::now().timestamp()))
}

pub(crate) fn clear_image_node_failures(account_ids: &[String]) {
    let state = ACTIVE_PROXY_STATE.lock().ok().and_then(|guard| guard.as_ref()?.upgrade());
    let Some(state) = state else { return };
    if let Ok(mut limits) = state.image_limits.lock() {
        for id in account_ids {
            limits.clear_node_failures(id);
        }
    };
}

pub(crate) fn clear_account_image_limit(account_id: &str) -> bool {
    let state = ACTIVE_PROXY_STATE.lock().ok().and_then(|guard| guard.as_ref()?.upgrade());
    if let Some(state) = state {
        if let Ok(mut limits) = state.image_limits.lock() {
            let changed = limits.clear_account(account_id);
            if changed {
                let _ = limits.save_to(&image_proxy::ImageLimits::path());
                println!("[ImageQuota] 主动清除账号 {} 生图冷却锁与旧用量缓存", account_id);
            }
            return changed;
        }
        return false;
    }
    let mut limits = image_proxy::ImageLimits::load();
    let changed = limits.clear_account(account_id);
    if changed {
        let _ = limits.save_to(&image_proxy::ImageLimits::path());
    }
    changed
}

pub(crate) async fn image_history_for_ui(store: &Arc<Mutex<AccountStore>>, days: u32, account: Option<&str>) -> Result<crate::image_history::Report, String> {
    let days = days.clamp(1, 90);
    let local = tauri::async_runtime::spawn_blocking({ let account=account.map(str::to_string); move || crate::image_history::report(days, account.as_deref()) })
        .await.map_err(|e|e.to_string())?;
    let config=store.lock().map_err(|e|e.to_string()).map(|s|(
        s.settings.remote_mode.clone(),s.settings.remote_server_url.clone(),s.settings.remote_server_url_fallback.clone(),s.settings.remote_shared_secret.clone()
    ))?;
    if config.0 != "client" || config.3.is_empty() { return Ok(local); }
    let key=crate::image_history::remote_cache_key(&config.1,&config.2,&config.3,days,account);
    let remote=crate::remote_client::fetch_image_history_best(&config.1,&config.2,&config.3,days,account).await;
    match remote {
        Ok(remote)=>{
            crate::image_history::cache_remote(&key,&remote);
            Ok(crate::image_history::merge(local,remote))
        },
        Err(_)=>{
            if let Some(mut cache)=crate::image_history::read_remote_cache(&key) {
                cache.report.remote_cached_at=Some(cache.saved_at);
                let mut report=crate::image_history::merge(local,cache.report);
                report.sources.retain(|source|source!="mini_mac");report.sources.push("mini_mac_cache".into());
                report.warnings.push("Mini Mac 暂时连接失败，当前显示上次同步的缓存。".into());
                return Ok(report);
            }
            let mut local=local;local.warnings.push("Mini Mac 暂时连接失败，远端数据未知；当前仅显示本机记录。".into());Ok(local)
        }
    }
}

/// Client UI merges Server observations with local direct-upstream observations.
const USAGE_KEYS: [&str; 6] = [
    "used_percent", "usage_fresh", "usage_resets_at", "usage_observed_at",
    "estimated_remaining_images", "estimated_window_images",
];

/// Header-derived image usage: the newer observation wins as a whole; an estimate
/// missing on that side is rebuilt from the other side's per-window images.
fn merge_image_usage(
    target: &mut serde_json::Map<String, serde_json::Value>,
    source: &serde_json::Map<String, serde_json::Value>,
) {
    let observed = |m: &serde_json::Map<String, serde_json::Value>| {
        m.get("usage_observed_at").and_then(|v| v.as_i64()).unwrap_or(i64::MIN)
    };
    let window = target.get("estimated_window_images").and_then(|v| v.as_i64())
        .or_else(|| source.get("estimated_window_images").and_then(|v| v.as_i64()));
    if observed(source) > observed(target) {
        for key in USAGE_KEYS {
            match source.get(key) {
                Some(value) => { target.insert(key.to_string(), value.clone()); }
                None => { target.remove(key); }
            }
        }
    }
    if let (Some(window), None, Some(used)) = (
        window,
        target.get("estimated_remaining_images"),
        target.get("used_percent").and_then(|v| v.as_f64()),
    ) {
        target.insert("estimated_window_images".into(), serde_json::json!(window));
        target.insert(
            "estimated_remaining_images".into(),
            serde_json::json!(((window as f64) * (100.0 - used) / 100.0).max(0.0).floor() as i64),
        );
    }
}

pub(crate) async fn image_quota_for_ui(store: &Arc<Mutex<AccountStore>>) -> serde_json::Value {
    let local = image_quota_snapshot();
    let config = store.lock().ok().map(|s| (
        s.settings.remote_mode.clone(), s.settings.remote_server_url.clone(),
        s.settings.remote_server_url_fallback.clone(), s.settings.remote_shared_secret.clone(),
    ));
    let Some((mode, primary, fallback, secret)) = config else { return local; };
    if mode != "client" || secret.is_empty() { return local; }
    let remote = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let base = crate::remote_client::resolve_base_url(&primary, &fallback).await.ok()?;
        crate::remote_client::fetch_image_quota(&base, &secret).await.ok()
    }).await.ok().flatten();
    let Some(mut remote) = remote else { return local; };
    if let (Some(target), Some(source)) = (remote.get_mut("accounts").and_then(|v| v.as_object_mut()), local.get("accounts").and_then(|v| v.as_object())) {
        for (id, quota) in source {
            let entry = target.entry(id.clone()).or_insert_with(|| serde_json::json!({}));
            if let (Some(target), Some(source)) = (entry.as_object_mut(), quota.as_object()) {
                merge_image_usage(target, source);
                for (key, value) in source {
                    if USAGE_KEYS.contains(&key.as_str()) {
                        continue;
                    }
                    if key == "generated_24h" {
                        let total = value.as_u64().unwrap_or(0) + target.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
                        target.insert(key.clone(), serde_json::json!(total));
                    } else if value.as_i64().is_some_and(|v| v > target.get(key).and_then(|v| v.as_i64()).unwrap_or(0)) {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
    }
    remote
}

/// Fire-and-forget metadata prewarm for the current or newly selected Google account.
/// This shares the exact ST cache and HTTP pool used by inference and never calls generateContent.
pub fn request_antigravity_prewarm(account_id: Option<String>) {
    let state = ACTIVE_PROXY_STATE
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref()?.upgrade());
    let Some(state) = state else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let started = std::time::Instant::now();
        match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            prewarm_antigravity_account(&state, account_id),
        )
        .await
        {
            Ok(Ok(id)) => println!(
                "[GooglePrewarm] account={} ready in {}ms",
                id,
                started.elapsed().as_millis()
            ),
            Ok(Err(error)) => eprintln!("[GooglePrewarm] skipped: {error}"),
            Err(_) => eprintln!("[GooglePrewarm] metadata warmup timed out"),
        }
    });
}

fn google_prewarm_target(store: &AccountStore, requested: Option<&str>) -> Option<String> {
    if store.settings.remote_mode != "client" || !store.settings.proxy_enabled {
        return None;
    }
    let current = store.settings.current_antigravity_account_id.as_deref()?;
    if requested.is_some_and(|id| id != current) {
        return None;
    }
    let account = store.accounts.get(current)?;
    (account.is_antigravity_oauth()
        && !account.is_banned
        && !account.is_logged_out
        && !account.is_token_invalid)
        .then(|| current.to_string())
}

async fn prewarm_antigravity_account(
    state: &ProxyState,
    account_id: Option<String>,
) -> Result<String, String> {
    let (id, primary, fallback, secret) = {
        let store = state.store.lock().map_err(|error| error.to_string())?;
        let id = google_prewarm_target(&store, account_id.as_deref())
            .ok_or("no eligible current Google account")?;
        let (primary, fallback) = antigravity_remote_urls(&store);
        (
            id,
            primary,
            fallback,
            store.settings.remote_shared_secret.clone(),
        )
    };
    let lease = match remote_antigravity_token_cache_get(&id) {
        Some(lease) => lease,
        None => {
            if secret.is_empty() {
                return Err("missing Mini Server secret".into());
            }
            let base = crate::remote_client::resolve_base_url(&primary, &fallback).await?;
            let leased =
                crate::remote_client::fetch_antigravity_token(&base, &secret, &id, false).await?;
            let entry = RemoteAntigravityTokenCacheEntry {
                access_token: leased.access_token,
                project_id: leased.project_id,
                expires_at: leased
                    .expires_at
                    .as_deref()
                    .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
                    .map(|value| value.with_timezone(&Utc))
                    .ok_or("Mini Server Google lease has invalid expiry")?,
            };
            remote_antigravity_token_cache_put(&id, entry.clone());
            entry
        }
    };
    let client = antigravity_http_client(state, &id)?;
    let user_agent = crate::antigravity::native::request_user_agent(&client).await;
    let response = client
        .post(crate::antigravity::native::FETCH_MODELS_URL)
        .bearer_auth(&lease.access_token)
        .header("content-type", "application/json")
        .header("user-agent", user_agent)
        .json(&serde_json::json!({"project":lease.project_id}))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("metadata returned HTTP {}", response.status()));
    }
    let _ = response.bytes().await.map_err(|error| error.to_string())?;
    Ok(id)
}

pub fn effective_listen_port(configured: u16) -> u16 {
    std::env::var("CODEX_SWITCHER_PROXY_PORT_OVERRIDE")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(configured)
}

/// 启动代理服务器
pub fn start(
    store: Arc<Mutex<AccountStore>>,
    port: u16,
    allow_lan: bool,
    app_handle: tauri::AppHandle,
    stats: Arc<ProxyStats>,
    tracker: Arc<TokenTracker>,
    ws_disconnect: Arc<tokio::sync::Notify>,
    switch_logger: Arc<SwitchLogger>,
    session_affinity: Arc<SessionAffinity>,
    session_routes: Arc<Mutex<SessionRoutesStore>>,
) -> tauri::async_runtime::JoinHandle<()> {
    if let Ok(store) = store.lock() { crate::image_history::import_legacy(&store); }
    let port = effective_listen_port(port);
    tauri::async_runtime::spawn(async move {
        let addr = if allow_lan {
            SocketAddr::from(([0, 0, 0, 0], port))
        } else {
            SocketAddr::from(([127, 0, 0, 1], port))
        };
        let listener = match TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[Proxy] 绑定端口 {} 失败: {}", port, e);
                return;
            }
        };

        println!("[Proxy] 代理服务器已启动，监听 {}:{}", addr.ip(), port);

        let client = Client::builder()
            .build()
            .expect("[Proxy] 构建 reqwest Client 失败");
        let chatgpt_http_client = Client::builder()
            .http1_only()
            .build()
            .expect("[Proxy] 构建 ChatGPT HTTP/1.1 Client 失败");

        let state = Arc::new(ProxyState {
            store,
            client,
            chatgpt_http_client,
            account_proxy_clients: Mutex::new(std::collections::HashMap::new()),
            antigravity_clients: Mutex::new(std::collections::HashMap::new()),
            app_handle,
            switching: AtomicBool::new(false),
            stats,
            tracker,
            ws_disconnect,
            switch_logger,
            session_affinity,
            session_routes,
            quota_cooldown: Arc::new(Mutex::new(std::collections::HashMap::new())),
            image_limits: Mutex::new(image_proxy::ImageLimits::load()),
            listen_port: port,
        });
        if let Ok(mut active) = ACTIVE_PROXY_STATE.lock() {
            *active = Some(Arc::downgrade(&state));
        }
        request_antigravity_prewarm(None);
        // Desktop can disable its composer after a usage poll, before it sends
        // another inference request. Recovery must not depend on a new 429.
        let weak_state = Arc::downgrade(&state);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                interval.tick().await;
                let Some(state) = weak_state.upgrade() else { break; };
                recover_exhausted_current(&state).await;
            }
        });

        loop {
            let (stream, peer_addr) = match listener.accept().await {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[Proxy] accept 失败: {}", e);
                    continue;
                }
            };

            let state = state.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let service = service_fn(move |req| {
                    let state = state.clone();
                    handle_request(state, req, peer_addr)
                });

                if let Err(e) = http1::Builder::new()
                    .keep_alive(true)
                    .serve_connection(io, service)
                    .with_upgrades()
                    .await
                {
                    if !e.is_incomplete_message() {
                        eprintln!("[Proxy] 连接 {} 错误: {}", peer_addr, e);
                    }
                }
            });
        }
    })
}

// ────────────────────────────────────────────────────────────────
// Token 管理
// ────────────────────────────────────────────────────────────────

/// 获取当前账号最新的 access_token + 认证模式
///
/// 默认：从本地 store + ~/.codex/auth.json 回读最新值。
/// client 模式：从 Server 拉取新鲜 token，回写本地 store；失败则回退本地。
///
/// 返回 (token, is_chatgpt_auth)
async fn get_current_token(state: &ProxyState) -> Result<(String, bool), String> {
    // 1) 从 store 取一小段快照，尽快释放锁
    let (current_id, remote_mode, primary, fallback, secret, current_is_relay) = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        let id = store
            .current
            .clone()
            .or_else(|| crate::relay_catalog::relay_only_account_id(&store))
            .ok_or("没有激活的账号")?;
        let current_is_relay = store
            .accounts
            .get(&id)
            .is_some_and(|account| account.is_relay());
        (
            id,
            store.settings.remote_mode.clone(),
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
            store.settings.remote_shared_secret.clone(),
            current_is_relay,
        )
    };

    // 2) client 模式：优先命中本地短缓存；miss 时去 Server 拿新鲜 token
    if remote_mode == "client" && !current_is_relay && !secret.is_empty() {
        if let Some((tok, is_chatgpt)) = remote_token_cache_get(&current_id) {
            return Ok((tok, is_chatgpt));
        }
        match crate::remote_client::resolve_base_url(&primary, &fallback).await {
            Ok(base) => {
                match crate::remote_client::fetch_token(&base, &secret, &current_id).await {
                    Ok(t) => {
                        // 回写本地 store，方便 UI 显示一致、quota 等字段也能看到
                        if let Ok(mut store) = state.store.lock() {
                            store.sync_account_from_auth_json(&current_id, t.auth_json.clone());
                            let _ = store.save();
                        }
                        // 用 Server 的新鲜 auth_json 强制覆写本机 ~/.codex/auth.json
                        // 目的：让本机 Codex CLI 永远读到新鲜 access_token，避免它自己触发 oauth refresh
                        // 使 refresh_token 在两端分叉。
                        // 用 extended_expiry 版本：把 expires_at 顶到 +24h，codex 永远不会主动 refresh。
                        // anchor 设置时跳过非 anchor 账号的写盘（保护手机 bridge 的 disk 镜像）
                        write_codex_auth_respecting_anchor(state, &current_id, &t.auth_json);
                        if let Some(tok) = AccountStore::extract_access_token(&t.auth_json) {
                            let is_chatgpt = tok.starts_with("eyJ");
                            remote_token_cache_put(&current_id, &tok, is_chatgpt);
                            return Ok((tok, is_chatgpt));
                        }
                        eprintln!("[Proxy] Server 返回的 auth_json 里没有 access_token");
                    }
                    Err(e) => eprintln!("[Proxy] client 模式 fetch_token 失败，回退本地: {}", e),
                }
            }
            Err(e) => eprintln!("[Proxy] client 模式 Server 不可达，回退本地: {}", e),
        }
    }

    // 3) 默认路径：本地 store + ~/.codex/auth.json
    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    // Relay 账号不与 disk auth.json 同步（disk 是 OAuth 身份，Relay 没 uid，
    // 每次 sync 都会被 sync_account_from_auth_json_inner 的身份校验拒绝并刷一行 log）
    let current_is_relay = store
        .accounts
        .get(&current_id)
        .map(|a| a.is_relay())
        .unwrap_or(false);
    if !current_is_relay {
        if let Ok(disk_auth) = AccountStore::read_codex_auth() {
            if store.sync_account_from_auth_json(&current_id, disk_auth) {
                let _ = store.save();
            }
        }
    }
    let account = store.accounts.get(&current_id).ok_or("当前账号不存在")?;
    let token = AccountStore::extract_access_token(&account.auth_json)
        .ok_or_else(|| "当前账号缺少 access_token".to_string())?;
    let is_chatgpt = token.starts_with("eyJ");
    Ok((token, is_chatgpt))
}

/// Never send base-quota traffic through a phone anchor at its text reserve.
/// Moves current to the next candidate; with none left the request fails instead
/// of exhausting the anchor (which would lock Codex.app until its reset).
fn leave_reserved_anchor(state: &ProxyState) -> Result<(), String> {
    let reserved = state.store.lock().ok().is_some_and(|store| {
        store.current.as_deref().is_some_and(|id| crate::anchor_text_reserve_reached(&store, id))
    });
    if !reserved {
        return Ok(());
    }
    let _guard = SwitchGuard::try_acquire(&state.switching);
    match pick_next_account(state) {
        PickResult::Found { id, .. } => {
            do_switch(state, &id, SwitchReason::QuotaThreshold)?;
            println!("[Proxy] 手机锚已到文本保留线，本次请求改用 {}", id);
            Ok(())
        }
        PickResult::Exhausted { .. } => {
            let reserve = state.store.lock().map(|s| s.settings.session_anchor_text_reserve_percent).unwrap_or(0);
            Err(format!(
                "其他账号额度均不可用；手机锚保留最后 {}% 以免 Codex.app 无法发送（可在设置中调低保留线）",
                reserve
            ))
        }
    }
}

fn account_limits(state: &ProxyState) -> Option<crate::account_limit::Limits> {
    state
        .store
        .lock()
        .ok()
        .and_then(|store| crate::account_limit::Limits::from_settings(&store.settings))
}

/// 文字请求开始前占一个单号名额（见 account_limit.rs）；当前请求已占过就跳过。
/// 名额挂在当前请求/这一轮上，结束时自动归还。排队超时照常放行。
async fn throttle_account(state: &ProxyState, account: &str) {
    let Some(limits) = account_limits(state) else { return };
    if crate::concurrency::current_holds(account) {
        return;
    }
    let (permit, waited) = crate::account_limit::acquire(account, limits).await;
    if waited > 0 {
        println!("[Proxy] account limit: {} waited {}ms", account, waited);
        crate::concurrency::note_current("limit_wait_ms", &waited.to_string());
    }
    match permit {
        Some(permit) => crate::concurrency::hold_current(permit),
        None => crate::concurrency::note_current("limit_timeout", "queue_timeout_passed"),
    }
}

/// 席位分摊：没有绑定的新会话分到最闲的可轮换订阅号（在途少、近 60 秒开得少者优先，
/// 平手随机），并立刻记绑定，让后续轮次粘在同一个号上。只在 current 是订阅号时生效。
fn spread_pick(state: &ProxyState, session_keys: &[String]) -> Option<(String, String)> {
    let store = state.store.lock().ok()?;
    if !store.settings.session_spread_enabled || session_keys.is_empty() {
        return None;
    }
    let current_is_oauth = store
        .current
        .as_deref()
        .and_then(|id| store.accounts.get(id))
        .is_some_and(|a| a.is_chatgpt_oauth());
    if !current_is_oauth {
        return None;
    }
    let mut best: Option<(String, (u32, u32, u128))> = None;
    for id in crate::spread_candidate_accounts(&store) {
        if is_in_cooldown(state, &id) {
            continue;
        }
        let Some(acc) = store.accounts.get(&id) else { continue };
        if !acc.cached_quota.as_ref().map_or(true, |q| q.has_usable_quota())
            || AccountStore::extract_access_token(&acc.auth_json).is_none()
        {
            continue;
        }
        let (in_flight, starts) = crate::account_limit::load(&id);
        let key = (in_flight, starts, uuid::Uuid::new_v4().as_u128());
        if best.as_ref().map_or(true, |(_, k)| key < *k) {
            best = Some((id, key));
        }
    }
    let (id, _) = best?;
    let token = AccountStore::extract_access_token(&store.accounts.get(&id)?.auth_json)?;
    drop(store);
    for key in session_keys {
        state.session_affinity.record_cache_hit(key, &id, 0);
    }
    println!("[Proxy] Session spread: {} → {}", session_keys[0], id);
    Some((id, token))
}

/// 席位分摊开启时，WS 握手按会话选号：已有健康绑定就沿用，否则分到最闲的号。
/// 握手阶段只有 header；codex 的 prompt_cache_key 与 session-id 相同，所以两种 key 都查/都记。
fn ws_spread_account(state: &ProxyState, headers: &hyper::HeaderMap) -> Option<(String, String)> {
    let enabled = state.store.lock().ok()?.settings.session_spread_enabled;
    if !enabled {
        return None;
    }
    let raw = ["session-id", "session_id", "x-session-id", "thread-id"]
        .iter()
        .find_map(|name| headers.get(*name).and_then(|v| v.to_str().ok()).filter(|v| !v.is_empty()))?
        .to_string();
    let keys = vec![format!("pck:{raw}"), format!("hdr:{raw}")];
    for key in &keys {
        let bound = {
            let store = state.store.lock().ok()?;
            state.session_affinity.lookup(key, |id| {
                !is_in_cooldown(state, id)
                    && store.accounts.get(id).is_some_and(|a| {
                        a.is_chatgpt_oauth()
                            && a.text_auto_switch_enabled
                            && !a.is_banned
                            && !a.is_logged_out
                            && !a.is_token_invalid
                            && !a.weekly_reserve_reached(chrono::Utc::now().timestamp())
                            && a.cached_quota.as_ref().map_or(true, |q| q.has_usable_quota())
                    })
            }).and_then(|id| {
                let token = AccountStore::extract_access_token(&store.accounts.get(&id)?.auth_json)?;
                Some((id, token))
            })
        };
        if bound.is_some() {
            return bound;
        }
    }
    spread_pick(state, &keys)
}

/// 优先按 session affinity 找一个健康的绑定账号；若 binding 还在并指向健康号 → 用它的 token；
/// 否则落回 current。**不修改 store.current**，纯本次请求级别的 token override。
///
/// 返回 (token, is_chatgpt, account_id_used, hard_routed)
/// - account_id 给 end_signal 记账用
/// - hard_routed=true 表示命中用户主动定义的"硬路由"（session_routes），
///   上层在 401/429 时应跳过 try_switch_and_retry / silent_refresh_current，
///   把上游错误原样透回（严格模式）。
async fn resolve_token_with_affinity(
    state: &ProxyState,
    session_key: Option<&str>,
    prefer_subscription: bool,
) -> Result<(String, bool, Option<String>, bool), String> {
    let Some(sk) = session_key else {
        if prefer_subscription { activate_priority_subscription(state); }
        if prefer_subscription { switch_credits_to_subscription(state); }
        if prefer_subscription { leave_reserved_anchor(state)?; }
        let (tok, is_cgpt) = get_current_token(state).await?;
        let cur = state.store.lock().ok().and_then(|s| {
            s.current
                .clone()
                .or_else(|| crate::relay_catalog::relay_only_account_id(&s))
        });
        return Ok((tok, is_cgpt, cur, false));
    };

    // 0) 用户级硬路由优先：session_id 命中 enabled route → 强制用绑定账号 token，
    //    即使账号被标 banned/logged_out 也照打（让上游回 401/403），不触发自动切号。
    let hard_route_hit: Option<(String, String, String)> = {
        let mut routes = SessionRoutesStore::lock(&state.session_routes);
        if let Some(route) = routes.find_enabled_by_session(sk) {
            let route_id = route.id.clone();
            let account_id = route.account_id.clone();
            // 取出 token + account name（用同一把 store lock，避免半路被切号）
            let pair = {
                let store = state.store.lock().map_err(|e| e.to_string())?;
                match store.accounts.get(&account_id) {
                    Some(acc) => match AccountStore::extract_access_token(&acc.auth_json) {
                        Some(tok) => Some((tok, acc.name.clone())),
                        None => {
                            eprintln!(
                                "[Proxy] Hard route 命中 {} → {}，但账号缺 access_token；按策略仍透传请求",
                                sk, account_id
                            );
                            None
                        }
                    },
                    None => {
                        eprintln!(
                            "[Proxy] Hard route 命中 {} → {}，但账号不存在；落回普通选号",
                            sk, account_id
                        );
                        None
                    }
                }
            };
            if let Some((token, name)) = pair {
                // 即使路由的账号已被标 banned/logged_out 也继续——严格模式由用户负责
                routes.record_hit(&route_id);
                let _ = routes.save();
                drop(routes);
                let is_chatgpt = token.starts_with("eyJ");
                println!("[Proxy] Hard route hit: {} → {}", sk, name);
                Some((token, account_id, name))
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((token, account_id, _name)) = hard_route_hit {
        let is_chatgpt = token.starts_with("eyJ");
        return Ok((token, is_chatgpt, Some(account_id), true));
    }

    if prefer_subscription { activate_priority_subscription(state); }
    if prefer_subscription { switch_credits_to_subscription(state); }

    // 1) 先看绑定的号是否健康（不依赖 quota，因为 cached_quota 可能滞后；只看 banned/logged_out/token_invalid）
    // 此外：当 current 不是 Relay 但 binding 指向 Relay 时，按 relay_auto_switch_in 决定是否
    // 用这条 binding——默认 false 即"不切到 Relay"，避免 affinity 把订阅号会话偷偷拉回 Relay 扣余额。
    let bound_account = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        let cur = store.current.clone();
        let cur_is_relay = cur
            .as_deref()
            .and_then(|id| store.accounts.get(id))
            .map(|a| a.is_relay())
            .unwrap_or(false);
        let allow_in = store.settings.relay_auto_switch_in;
        let priority = crate::priority_subscription_account(&store)
            .filter(|_| prefer_subscription)
            .filter(|account| !is_in_cooldown(state, &account.id))
            .map(|account| account.id.as_str());
        let bid = state.session_affinity.lookup(sk, |id| {
            if priority.is_some_and(|priority| priority != id) {
                return false;
            }
            store
                .accounts
                .get(id)
                .map(|a| {
                    // 基础健康：没被打三个 flag
                    let basic_ok = !a.is_banned && !a.is_logged_out && !a.is_token_invalid
                        && !crate::should_defer_session_anchor(&store, id)
                        && !(prefer_subscription && crate::anchor_text_reserve_reached(&store, id));
                    if !basic_ok {
                        return false;
                    }
                    // Relay 没有 5h/周配额概念，跳过额度检查
                    if a.is_relay() {
                        return true;
                    }
                    // 5h / 周配额耗尽时也认为不健康 —— 否则 ChatGPT 上游会做
                    // 静默 mid-stream RST（不是干净 429），codex 看到 transport error
                    // 反复重连 5/5 仍失败。把这种"软失效"也从 affinity 候选剔除。
                    match a.cached_quota.as_ref() {
                        Some(q) => q.has_usable_quota()
                            && (!prefer_subscription || crate::subscription_candidate_before_credits(&store, id).is_none()),
                        None => true, // 没缓存就给个 benefit of doubt
                    }
                })
                .unwrap_or(false)
        });
        match bid {
            // 绑定的就是当前号也必须沿用：以前这里落空后会走席位分摊重新选号，
            // 多个号可分摊时同一会话每轮都可能换号，提示词缓存全丢。
            Some(id) if Some(&id) == cur.as_ref() => Some(id),
            Some(id) => {
                let bound_is_relay = store
                    .accounts
                    .get(&id)
                    .map(|a| a.is_relay())
                    .unwrap_or(false);
                if !allow_in && !cur_is_relay && bound_is_relay {
                    println!(
                        "[Proxy] affinity binding 指向 Relay 但 current 不是 Relay 且 relay_auto_switch_in=false，忽略 binding"
                    );
                    None
                } else {
                    Some(id)
                }
            }
            _ => None,
        }
    };

    if let Some(account_id) = bound_account {
        let token = {
            let store = state.store.lock().map_err(|e| e.to_string())?;
            let acc = store
                .accounts
                .get(&account_id)
                .ok_or_else(|| "session 绑定账号不存在".to_string())?;
            AccountStore::extract_access_token(&acc.auth_json)
                .ok_or_else(|| "session 绑定账号缺 access_token".to_string())?
        };
        let is_chatgpt = token.starts_with("eyJ");
        println!("[Proxy] Session affinity hit: {} → {}", sk, account_id);
        return Ok((token, is_chatgpt, Some(account_id), false));
    }

    if let Some((account_id, token)) = spread_pick(state, &[sk.to_string()]) {
        let is_chatgpt = token.starts_with("eyJ");
        return Ok((token, is_chatgpt, Some(account_id), false));
    }

    if prefer_subscription { leave_reserved_anchor(state)?; }
    let (tok, is_cgpt) = get_current_token(state).await?;
    let cur = state.store.lock().ok().and_then(|s| {
        s.current
            .clone()
            .or_else(|| crate::relay_catalog::relay_only_account_id(&s))
    });
    Ok((tok, is_cgpt, cur, false))
}

/// 根据账号类型选定上游 URL 和 Host header。
///
/// - `is_chatgpt=true` → ChatGPT 订阅那条路径（去掉 `/v1` 前缀）
/// - `is_chatgpt=false` + `relay_base_url=Some(b)` → 中转站 b + 原始 path
/// - `is_chatgpt=false` + `relay_base_url=None` → 官方 api.openai.com + 原始 path
fn get_upstream(
    is_chatgpt: bool,
    relay_base_url: Option<&str>,
    path_and_query: &str,
) -> (String, String) {
    if is_chatgpt {
        // 客户端路径: /v1/responses (因为 OPENAI_BASE_URL 带 /v1)
        // ChatGPT 上游: /backend-api/codex/responses (不含 /v1)
        let path = path_and_query.strip_prefix("/v1").unwrap_or(path_and_query);
        let url = format!("{}{}", CHATGPT_ORIGIN, path);
        (url, CHATGPT_HOST.to_string())
    } else if let Some(base) = relay_base_url {
        // 中转站: 用账号上的 base_url + 原始 path（保留 /v1 前缀）
        let base = base.trim_end_matches('/');
        let host = url::Url::parse(base)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
            .unwrap_or_else(|| API_HOST.to_string());
        (format!("{}{}", base, path_and_query), host)
    } else {
        // 官方 API key: 转发到 api.openai.com + 原始路径（保留 /v1）
        let url = format!("{}{}", API_ORIGIN, path_and_query);
        (url, API_HOST.to_string())
    }
}

/// 从 store 取指定账号的 relay_base_url（仅 Relay 类型；其它返回 None）。
fn account_relay_base_url(state: &ProxyState, account_id: &str) -> Option<String> {
    let store = state.store.lock().ok()?;
    let acc = store.accounts.get(account_id)?;
    if acc.is_relay() {
        acc.relay_base_url.clone()
    } else {
        None
    }
}

/// 中转站请求路由信息：当 store.current 是 Relay 时返回 Some。
#[derive(Debug, Clone)]
struct RelayRoute {
    #[allow(dead_code)]
    account_id: String,
    model_map: Option<std::collections::HashMap<String, String>>,
    model_fallback: Option<String>,
    /// `"responses"`（默认 / 上游原生）或 `"chat_completions"`（GLM 走翻译）
    protocol: String,
    /// Relay 配的 API key（chat_completions 模式下用作上游 Authorization）
    api_key: Option<String>,
    /// Relay base_url，便于在 chat_completions 模式下重写为 `<base>/chat/completions`
    base_url: Option<String>,
}

#[derive(Debug, Clone)]
struct AntigravityRoute {
    account_id: String,
    selected_at_start: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    project_id: String,
    expires_at: Option<chrono::DateTime<Utc>>,
}

fn request_model(body: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()?
        .get("model")?
        .as_str()
        .map(ToOwned::to_owned)
}

fn decode_request_body_for_routing(
    headers: &hyper::HeaderMap,
    body: &Bytes,
) -> Result<Bytes, String> {
    let encoding = headers
        .get(hyper::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_ascii_lowercase());
    match encoding.as_deref() {
        Some("zstd") | Some("x-zstd") => zstd::decode_all(body.as_ref())
            .map(Bytes::from)
            .map_err(|error| format!("zstd request decompression failed: {error}")),
        Some("gzip") | Some("x-gzip") => {
            use std::io::Read;
            let mut decoder = flate2::read::GzDecoder::new(body.as_ref());
            let mut decoded = Vec::with_capacity(body.len().saturating_mul(4));
            decoder
                .read_to_end(&mut decoded)
                .map(|_| Bytes::from(decoded))
                .map_err(|error| format!("gzip request decompression failed: {error}"))
        }
        Some("deflate") => {
            use std::io::Read;
            let mut decoder = flate2::read::DeflateDecoder::new(body.as_ref());
            let mut decoded = Vec::with_capacity(body.len().saturating_mul(4));
            decoder
                .read_to_end(&mut decoded)
                .map(|_| Bytes::from(decoded))
                .map_err(|error| format!("deflate request decompression failed: {error}"))
        }
        _ => Ok(body.clone()),
    }
}

fn antigravity_routes(state: &ProxyState, model_id: &str) -> Vec<AntigravityRoute> {
    let Ok(store) = state.store.lock() else {
        return Vec::new();
    };
    antigravity_routes_from_store(&store, model_id)
}

fn antigravity_routes_from_store(store: &AccountStore, model_id: &str) -> Vec<AntigravityRoute> {
    let client_mode = store.settings.remote_mode == "client";
    let selected_id = store.settings.current_antigravity_account_id.as_deref();
    let mut routes: Vec<(bool, f64, Option<chrono::DateTime<Utc>>, AntigravityRoute)> = store
        .accounts
        .values()
        .filter(|account| {
            account.effective_kind() == AccountKind::AntigravityOauth
                && !account.is_banned
                && !account.is_logged_out
                && !account.is_token_invalid
        })
        .filter_map(|account| {
            let quota_score = crate::antigravity::quota::model_candidate_score(
                &account.auth_json,
                model_id,
                Utc::now(),
            )?;
            if let Some(quotas) = account
                .auth_json
                .get("model_quotas")
                .and_then(serde_json::Value::as_object)
            {
                if !quotas.is_empty() && !quotas.contains_key(model_id) {
                    return None;
                }
            }
            let tokens = account.auth_json.get("tokens");
            let access_token = tokens
                .and_then(|tokens| tokens.get("access_token"))
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned);
            let refresh_token = tokens
                .and_then(|tokens| tokens.get("refresh_token"))
                .and_then(serde_json::Value::as_str)
                .or(account.refresh_token.as_deref())
                .map(ToOwned::to_owned);
            if !client_mode && (access_token.is_none() || refresh_token.is_none()) {
                return None;
            }
            Some((
                selected_id == Some(account.id.as_str()),
                quota_score,
                account.last_used,
                AntigravityRoute {
                    account_id: account.id.clone(),
                    selected_at_start: selected_id.map(ToOwned::to_owned),
                    access_token,
                    refresh_token,
                    project_id: account.auth_json.get("project_id")?.as_str()?.to_string(),
                    expires_at: tokens
                        .and_then(|tokens| tokens.get("expires_at"))
                        .and_then(serde_json::Value::as_str)
                        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
                        .map(|value| value.with_timezone(&Utc)),
                },
            ))
        })
        .collect();
    routes.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| {
                right
                    .1
                    .partial_cmp(&left.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.2.cmp(&right.2))
    });
    routes.into_iter().map(|(_, _, _, route)| route).collect()
}

fn has_antigravity_account(state: &ProxyState) -> bool {
    state
        .store
        .lock()
        .map(|store| {
            store.accounts.values().any(|account| {
                account.effective_kind() == AccountKind::AntigravityOauth
                    && !account.is_banned
                    && !account.is_logged_out
                    && !account.is_token_invalid
            })
        })
        .unwrap_or(false)
}

fn antigravity_models_for_state(state: &ProxyState) -> Vec<crate::antigravity::AntigravityModel> {
    state
        .store
        .lock()
        .map(|store| antigravity_models_from_store(&store))
        .unwrap_or_default()
}

fn antigravity_models_from_store(
    store: &AccountStore,
) -> Vec<crate::antigravity::AntigravityModel> {
    let live_ids = store
        .accounts
        .values()
        .filter(|account| {
            account.is_antigravity_oauth()
                && !account.is_logged_out
                && !account.is_banned
                && !account.is_token_invalid
        })
        .flat_map(|account| {
            crate::antigravity::quota::read_model_quotas(&account.auth_json).into_keys()
        });
    crate::antigravity::models::catalog_from_live_ids(live_ids)
}

fn antigravity_model_available(state: &ProxyState, id: &str) -> bool {
    antigravity_models_for_state(state)
        .iter()
        .any(|model| model.id == id)
}

fn antigravity_remote_urls(store: &AccountStore) -> (String, String) {
    match std::env::var("CODEX_SWITCHER_ANTIGRAVITY_SERVER_URL_OVERRIDE") {
        Ok(url) if !url.trim().is_empty() => (url, String::new()),
        _ => (
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
        ),
    }
}

async fn refresh_antigravity_route_if_needed(
    state: &ProxyState,
    mut route: AntigravityRoute,
) -> Result<AntigravityRoute, String> {
    let (remote_mode, primary, fallback, secret) = {
        let store = state.store.lock().map_err(|error| error.to_string())?;
        let (primary, fallback) = antigravity_remote_urls(&store);
        (
            store.settings.remote_mode.clone(),
            primary,
            fallback,
            store.settings.remote_shared_secret.clone(),
        )
    };
    if remote_mode == "client" {
        if let Some(cached) = remote_antigravity_token_cache_get(&route.account_id) {
            route.access_token = Some(cached.access_token);
            route.project_id = cached.project_id;
            route.expires_at = Some(cached.expires_at);
            return Ok(route);
        }
        if secret.is_empty() {
            return Err("Client mode has no remote_shared_secret for Google token lease".into());
        }
        let base = crate::remote_client::resolve_base_url(&primary, &fallback).await?;
        let leased =
            crate::remote_client::fetch_antigravity_token(&base, &secret, &route.account_id, false)
                .await?;
        let expires_at = leased
            .expires_at
            .as_deref()
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|value| value.with_timezone(&Utc))
            .ok_or_else(|| "Server Google token lease has no valid expires_at".to_string())?;
        let cached = RemoteAntigravityTokenCacheEntry {
            access_token: leased.access_token,
            project_id: leased.project_id,
            expires_at,
        };
        route.access_token = Some(cached.access_token.clone());
        route.project_id = cached.project_id.clone();
        route.expires_at = Some(cached.expires_at);
        remote_antigravity_token_cache_put(&route.account_id, cached);
        return Ok(route);
    }

    let refresh_needed = route
        .expires_at
        .map(|expires| expires <= Utc::now() + chrono::Duration::minutes(5))
        .unwrap_or(true);
    if !refresh_needed {
        return Ok(route);
    }
    let refresh_token = route
        .refresh_token
        .as_deref()
        .ok_or_else(|| "Antigravity account has no refresh token".to_string())?;
    let config = crate::antigravity::oauth::OAuthClientConfig::from_environment();
    let tokens =
        crate::antigravity::oauth::refresh_access_token(&state.client, &config, refresh_token)
            .await?;
    route.access_token = Some(tokens.access_token);
    if let Some(refresh_token) = tokens.refresh_token {
        route.refresh_token = Some(refresh_token);
    }
    route.expires_at = Some(Utc::now() + chrono::Duration::seconds(tokens.expires_in));

    let mut store = state.store.lock().map_err(|e| e.to_string())?;
    let account = store
        .accounts
        .get_mut(&route.account_id)
        .ok_or_else(|| "Antigravity account disappeared during refresh".to_string())?;
    account.refresh_token = route.refresh_token.clone();
    if let Some(object) = account.auth_json.as_object_mut() {
        let tokens = object
            .entry("tokens")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(tokens) = tokens.as_object_mut() {
            tokens.insert(
                "access_token".to_string(),
                serde_json::Value::String(route.access_token.clone().unwrap_or_default()),
            );
            if let Some(refresh_token) = route.refresh_token.clone() {
                tokens.insert(
                    "refresh_token".to_string(),
                    serde_json::Value::String(refresh_token),
                );
            }
            if let Some(expires_at) = route.expires_at {
                tokens.insert(
                    "expires_at".to_string(),
                    serde_json::Value::String(expires_at.to_rfc3339()),
                );
            }
        }
        object.insert(
            "last_refresh".to_string(),
            serde_json::Value::String(Utc::now().to_rfc3339()),
        );
    }
    store.save()?;
    Ok(route)
}

async fn force_remote_antigravity_route(
    state: &ProxyState,
    mut route: AntigravityRoute,
) -> Result<AntigravityRoute, String> {
    let (primary, fallback, secret) = {
        let store = state.store.lock().map_err(|error| error.to_string())?;
        if store.settings.remote_mode != "client" {
            return Err("not in client mode".to_string());
        }
        let (primary, fallback) = antigravity_remote_urls(&store);
        (
            primary,
            fallback,
            store.settings.remote_shared_secret.clone(),
        )
    };
    let base = crate::remote_client::resolve_base_url(&primary, &fallback).await?;
    let leased =
        crate::remote_client::fetch_antigravity_token(&base, &secret, &route.account_id, true)
            .await?;
    let expires_at = leased
        .expires_at
        .as_deref()
        .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
        .map(|value| value.with_timezone(&Utc))
        .ok_or_else(|| "Server Google token lease has no valid expires_at".to_string())?;
    let cached = RemoteAntigravityTokenCacheEntry {
        access_token: leased.access_token,
        project_id: leased.project_id,
        expires_at,
    };
    route.access_token = Some(cached.access_token.clone());
    route.project_id = cached.project_id.clone();
    route.expires_at = Some(cached.expires_at);
    remote_antigravity_token_cache_put(&route.account_id, cached);
    Ok(route)
}

fn antigravity_http_client(state: &ProxyState, account_id: &str) -> Result<Client, String> {
    let mut clients = state
        .antigravity_clients
        .lock()
        .map_err(|error| error.to_string())?;
    if let Some(client) = clients.get(account_id) {
        return Ok(client.clone());
    }
    let client = crate::antigravity::native::build_http_client()?;
    clients.insert(account_id.to_string(), client.clone());
    Ok(client)
}

async fn handle_antigravity_response(
    state: Arc<ProxyState>,
    method: Method,
    path_and_query: &str,
    body: Bytes,
) -> Response<ProxyBody> {
    let path = path_and_query.split('?').next().unwrap_or("");
    if method != Method::POST || !(path == "/v1/responses" || path.ends_with("/responses")) {
        return error_response(
            StatusCode::NOT_FOUND,
            "Antigravity route only supports /v1/responses",
        );
    }
    let model = request_model(&body).unwrap_or_default();
    let stream = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| value.get("stream").and_then(serde_json::Value::as_bool))
        .unwrap_or(false);
    let routes = antigravity_routes(&state, &model);
    if routes.is_empty() {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "No Google account has quota for this Antigravity model",
        );
    }
    let mut last_error = "Antigravity request failed".to_string();
    let mut last_status = StatusCode::BAD_GATEWAY;
    for route in routes {
        last_status = StatusCode::BAD_GATEWAY;
        let mut route = match refresh_antigravity_route_if_needed(&state, route).await {
            Ok(route) => route,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        let (payload, mut translator_state) =
            match crate::antigravity::translate::responses_to_antigravity(
                &body,
                &model,
                &route.project_id,
            ) {
                Ok(value) => value,
                Err(error) => return error_response(StatusCode::BAD_REQUEST, &error),
            };
        let antigravity_client = match antigravity_http_client(&state, &route.account_id) {
            Ok(client) => client,
            Err(error) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error),
        };
        let user_agent = crate::antigravity::native::request_user_agent(&antigravity_client).await;
        let endpoint = if stream {
            crate::antigravity::native::STREAM_URL
        } else {
            crate::antigravity::native::GENERATE_URL
        };
        let mut response = match antigravity_client
            .post(endpoint)
            .bearer_auth(route.access_token.as_deref().unwrap_or_default())
            .header("content-type", "application/json")
            .header("user-agent", user_agent)
            .body(payload.clone())
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                last_error = format!("Antigravity request failed: {error}");
                continue;
            }
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED && route.refresh_token.is_none() {
            remote_antigravity_token_cache_remove(&route.account_id);
            route = match force_remote_antigravity_route(&state, route).await {
                Ok(route) => route,
                Err(error) => {
                    last_error = format!("Server Google token force refresh failed: {error}");
                    continue;
                }
            };
            response = match antigravity_client
                .post(endpoint)
                .bearer_auth(route.access_token.as_deref().unwrap_or_default())
                .header("content-type", "application/json")
                .header(
                    "user-agent",
                    crate::antigravity::native::request_user_agent(&antigravity_client).await,
                )
                .body(payload)
                .send()
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    last_error = format!("Antigravity retry failed: {error}");
                    continue;
                }
            };
        }
        let status = response.status();
        if status.as_u16() == 429 {
            last_status = StatusCode::TOO_MANY_REQUESTS;
            let _ = response.bytes().await;
            if let Ok(mut store) = state.store.lock() {
                if let Some(account) = store.accounts.get_mut(&route.account_id) {
                    crate::antigravity::quota::mark_model_exhausted(&mut account.auth_json, &model);
                }
                let _ = store.save();
            }
            last_error = format!("Google account exhausted quota for {model}");
            continue;
        }
        if !status.is_success() {
            last_status = status;
            let error_body = response.text().await.unwrap_or_default();
            let preview: String = error_body.chars().take(500).collect();
            last_error = format!("Antigravity upstream returned HTTP {status}: {preview}");
            // Invalid request shape is not an account problem. Do not send the
            // same malformed tool request across every Google identity.
            if status == reqwest::StatusCode::BAD_REQUEST {
                return error_response(StatusCode::BAD_REQUEST, &last_error);
            }
            continue;
        }
        let selection_changed = if let Ok(mut store) = state.store.lock() {
            let changed = store.adopt_antigravity_after_success(
                &route.account_id,
                route.selected_at_start.as_deref(),
            );
            if changed {
                let _ = store.save();
            }
            changed
        } else {
            false
        };
        if selection_changed {
            let _ = state.app_handle.emit("accounts-updated", ());
        }
        schedule_antigravity_success_refresh(
            state.clone(),
            antigravity_client.clone(),
            route.clone(),
        );
        if stream {
            let mut headers = response.headers().clone();
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("text/event-stream"),
            );
            headers.insert(
                reqwest::header::CACHE_CONTROL,
                reqwest::header::HeaderValue::from_static("no-cache"),
            );
            let status = response.status();
            let translated_stream = antigravity_codex_stream(response, translator_state, model);
            return build_stream_response_from_parts(
                status,
                headers,
                Bytes::new(),
                translated_stream,
                Some(state.tracker.clone()),
                None,
                None,
            );
        }
        let raw = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                last_error = format!("Antigravity response read failed: {error}");
                continue;
            }
        };
        let translated = match crate::antigravity::translate::antigravity_response_to_codex(
            &raw,
            &mut translator_state,
            &model,
            stream,
        ) {
            Ok(value) => value,
            Err(error) => return error_response(StatusCode::BAD_GATEWAY, &error),
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(
                "content-type",
                if stream {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            )
            .header("cache-control", "no-cache")
            .body(full_body(Bytes::from(translated)))
            .unwrap_or_else(|_| {
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Antigravity response build failed",
                )
            });
    }
    error_response(last_status, &last_error)
}

fn schedule_antigravity_success_refresh(
    state: Arc<ProxyState>,
    client: Client,
    route: AntigravityRoute,
) {
    tokio::spawn(async move {
        let latest_quotas = crate::antigravity::quota::fetch_model_quotas(
            &client,
            route.access_token.as_deref().unwrap_or_default(),
            &route.project_id,
        )
        .await
        .ok();
        if let Ok(mut store) = state.store.lock() {
            if let Some(account) = store.accounts.get_mut(&route.account_id) {
                account.last_used = Some(Utc::now());
                if let Some(ref quotas) = latest_quotas {
                    crate::antigravity::quota::write_model_quotas(&mut account.auth_json, quotas);
                }
            }
            let _ = store.save();
        }
    });
}

struct AntigravityCodexStream {
    upstream: ByteStream,
    buffer: Vec<u8>,
    queued: std::collections::VecDeque<Bytes>,
    translator: crate::relay_translate::TranslatorState,
    model: String,
    upstream_done: bool,
    finalized: bool,
    failed: bool,
    finish_reason: Option<String>,
}

fn antigravity_codex_stream(
    response: reqwest::Response,
    mut translator: crate::relay_translate::TranslatorState,
    model: String,
) -> ByteStream {
    let mut queued = std::collections::VecDeque::new();
    queued.push_back(Bytes::from(crate::relay_translate::emit_google_created(
        &mut translator,
    )));
    let state = AntigravityCodexStream {
        upstream: response.bytes_stream().boxed(),
        buffer: Vec::new(),
        queued,
        translator,
        model,
        upstream_done: false,
        finalized: false,
        failed: false,
        finish_reason: None,
    };
    futures_util::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(bytes) = state.queued.pop_front() {
                return Some((Ok(bytes), state));
            }
            while let Some(data) = pop_sse_data(&mut state.buffer) {
                if data == b"[DONE]" {
                    state.upstream_done = true;
                    if state.finish_reason.is_none() {
                        state.finish_reason = Some("STOP".into());
                    }
                    break;
                }
                match crate::antigravity::translate::inspect_stream_event(&data) {
                    Ok(Some(reason)) => state.finish_reason = Some(reason),
                    Ok(None) => {}
                    Err(error) => {
                        state.failed = true;
                        state.buffer.clear();
                        state
                            .queued
                            .push_back(Bytes::from(crate::relay_translate::emit_failed(
                                &mut state.translator,
                                "upstream_error",
                                &error,
                            )));
                        break;
                    }
                }
                if let Some(chat_chunk) =
                    crate::antigravity::translate::antigravity_sse_event_to_chat_chunk(
                        &data,
                        &state.model,
                    )
                {
                    for event in
                        crate::relay_translate::handle_chunk(&mut state.translator, &chat_chunk)
                    {
                        state.queued.push_back(Bytes::from(event));
                    }
                }
            }
            if let Some(bytes) = state.queued.pop_front() {
                return Some((Ok(bytes), state));
            }
            if state.failed {
                return None;
            }
            if state.upstream_done {
                if !state.finalized {
                    state.finalized = true;
                    let completed = crate::antigravity::translate::finish_codex_stream(
                        &mut state.translator,
                        state.finish_reason.as_deref(),
                    );
                    return Some((Ok(Bytes::from(completed)), state));
                }
                return None;
            }
            match state.upstream.next().await {
                Some(Ok(bytes)) => state.buffer.extend_from_slice(&bytes),
                Some(Err(_error)) => {
                    state.failed = true;
                    let event = crate::relay_translate::emit_failed(
                        &mut state.translator,
                        "upstream_connection_error",
                        "Google stream connection closed before completion",
                    );
                    return Some((Ok(Bytes::from(event)), state));
                }
                None => {
                    state.upstream_done = true;
                    state.buffer.extend_from_slice(b"\n\n");
                }
            }
        }
    })
    .boxed()
}

fn pop_sse_data(buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
    loop {
        let (end, delimiter_len) = buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|end| (end, 4))
            .or_else(|| {
                buffer
                    .windows(2)
                    .position(|window| window == b"\n\n")
                    .map(|end| (end, 2))
            })?;
        let event: Vec<u8> = buffer.drain(..end).collect();
        buffer.drain(..delimiter_len);
        let mut data = Vec::new();
        for line in event.split(|byte| *byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Some(value) = line.strip_prefix(b"data:") {
                if !data.is_empty() {
                    data.push(b'\n');
                }
                data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
            }
        }
        if !data.is_empty() {
            return Some(data);
        }
        // Skip comments/heartbeats without hiding a subsequent event already buffered.
    }
}

fn antigravity_codex_catalog_entry(
    model: &crate::antigravity::AntigravityModel,
    template: Option<&serde_json::Value>,
) -> serde_json::Value {
    let default_reasoning_level = model.default_thinking_level;
    let mut entry = template.cloned().unwrap_or_else(|| serde_json::json!({}));
    let Some(object) = entry.as_object_mut() else {
        return serde_json::json!({});
    };
    object.insert("slug".into(), serde_json::json!(model.id));
    object.insert("display_name".into(), serde_json::json!(model.display_name));
    object.insert("description".into(), serde_json::json!(model.description));
    // The native GPT template is borrowed only for catalog shape. None of its
    // system prompt belongs to Google/Claude models: partial phrase stripping
    // previously leaked later "As Codex" paragraphs and scripted their identity.
    object.insert("base_instructions".into(), serde_json::json!(""));
    if let Some(model_messages) = object
        .get_mut("model_messages")
        .and_then(serde_json::Value::as_object_mut)
    {
        model_messages.insert("instructions_template".into(), serde_json::json!(""));
    }
    object.insert(
        "context_window".into(),
        serde_json::json!(model.context_length),
    );
    object.insert(
        "max_context_window".into(),
        serde_json::json!(model.context_length),
    );
    object.insert(
        "max_output_tokens".into(),
        serde_json::json!(model.max_completion_tokens),
    );
    object.insert(
        "input_modalities".into(),
        serde_json::json!(model.input_modalities),
    );
    object.insert(
        "output_modalities".into(),
        serde_json::json!(model.output_modalities),
    );
    object.insert(
        "supported_reasoning_levels".into(),
        serde_json::Value::Array(
            model
                .thinking_levels
                .iter()
                .map(|effort| {
                    serde_json::json!({
                        "effort": effort,
                        "description": format!("Antigravity {effort} thinking"),
                    })
                })
                .collect(),
        ),
    );
    object.insert(
        "default_reasoning_level".into(),
        serde_json::json!(default_reasoning_level),
    );
    object.insert(
        "default_reasoning_summary".into(),
        serde_json::json!("auto"),
    );
    object.insert(
        "supports_parallel_tool_calls".into(),
        serde_json::json!(true),
    );
    object.insert("prefer_websockets".into(), serde_json::json!(true));
    object.insert("supports_websockets".into(), serde_json::json!(true));
    object.insert(
        "supports_image_detail_original".into(),
        serde_json::json!(true),
    );
    object.insert("multi_agent_version".into(), serde_json::json!("v2"));
    object.insert("shell_type".into(), serde_json::json!("shell_command"));
    object.insert("tool_mode".into(), serde_json::Value::Null);
    object.insert("visibility".into(), serde_json::json!("list"));
    object.insert("supported_in_api".into(), serde_json::json!(true));
    object.insert("priority".into(), serde_json::json!(40));
    // Never inherit lifecycle metadata from the native model used as a schema
    // template. Codex Desktop treats a past `upgrade.retirement_at` as a hard
    // disable signal and aborts the turn before any request reaches the proxy.
    object.insert("upgrade".into(), serde_json::Value::Null);
    object.insert("retirement_at".into(), serde_json::Value::Null);
    entry
}

fn build_augmented_models_headers(
    req_headers: &hyper::HeaderMap,
    upstream_host: &str,
) -> reqwest::header::HeaderMap {
    let mut headers = build_upstream_headers(req_headers, upstream_host);
    // Native validators and ranges describe a different catalog. Merging local
    // models requires the complete native body, even if its revision is unchanged.
    for name in [
        reqwest::header::IF_NONE_MATCH,
        reqwest::header::IF_MODIFIED_SINCE,
        reqwest::header::IF_MATCH,
        reqwest::header::IF_UNMODIFIED_SINCE,
        reqwest::header::IF_RANGE,
        reqwest::header::RANGE,
    ] {
        headers.remove(name);
    }
    headers
}

async fn handle_models_with_antigravity(
    state: Arc<ProxyState>,
    req_headers: &hyper::HeaderMap,
    path_and_query: &str,
) -> Response<ProxyBody> {
    // Native relays do not necessarily implement Codex's /models metadata API.
    // If a relay is current, serve its configured catalog locally. The normal
    // ChatGPT-current path below still fetches and preserves the native GPT list.
    let local_relay_catalog = state.store.lock().ok().and_then(|store| {
        let current = store.current.as_ref().and_then(|id| store.accounts.get(id));
        if current.is_some_and(|a| !a.is_relay()) {
            return None;
        }
        let configured = crate::relay_catalog::models(&store);
        if configured.is_empty() {
            return None;
        }
        Some(configured)
    });
    if let Some(configured) = local_relay_catalog {
        let mut models: Vec<serde_json::Value> = configured
            .iter()
            .map(|model| crate::relay_catalog::catalog_entry(model, None))
            .collect();
        if let Ok(store) = state.store.lock() {
            for model in crate::relay_catalog::candidates(&store) {
                let mut entry = crate::relay_catalog::catalog_entry(&model, None);
                entry["visibility"] = serde_json::json!("hide");
                models.push(entry);
            }
        }
        if has_antigravity_account(&state) {
            models.extend(
                crate::antigravity::models::grouped_display_models(&antigravity_models_for_state(
                    &state,
                ))
                .iter()
                .map(|model| antigravity_codex_catalog_entry(model, None)),
            );
        }
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(full_body(Bytes::from(
                serde_json::json!({"models":models}).to_string(),
            )))
            .unwrap();
    }
    let (token, is_chatgpt) = match get_current_token(&state).await {
        Ok(value) => value,
        Err(error) => return error_response(StatusCode::UNAUTHORIZED, &error),
    };
    let (current_account_id, relay_base_url, chatgpt_account_id) = {
        let store = match state.store.lock() {
            Ok(store) => store,
            Err(error) => {
                return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string())
            }
        };
        let account = store
            .current
            .as_deref()
            .and_then(|id| store.accounts.get(id));
        (
            store.current.clone(),
            account
                .filter(|account| account.is_relay())
                .and_then(|account| account.relay_base_url.clone()),
            account.and_then(|account| AccountStore::extract_account_id(&account.auth_json)),
        )
    };
    let (url, host) = get_upstream(is_chatgpt, relay_base_url.as_deref(), path_and_query);
    let mut headers = build_augmented_models_headers(req_headers, &host);
    headers.insert(
        reqwest::header::AUTHORIZATION,
        match reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")) {
            Ok(value) => value,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        },
    );
    if is_chatgpt {
        if let Some(account_id) = chatgpt_account_id {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&account_id) {
                headers.insert(
                    reqwest::header::HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
                    value,
                );
            }
        }
    }
    // This endpoint parses and augments JSON, so do not forward the caller's
    // compression negotiation (the shared passthrough client doesn't decode it).
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    if is_chatgpt {
        let identity = client_identity_for_account(&state, current_account_id.as_deref());
        unify_client_identity_headers(&mut headers, &identity);
    }
    let client = if is_chatgpt {
        match chatgpt_http_client_for_account(&state, current_account_id.as_deref()) {
            Ok(c) => c,
            Err(error) => {
                if let Some(aid) = current_account_id.as_deref() {
                    record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &error);
                }
                return error_response(StatusCode::BAD_GATEWAY, &error);
            }
        }
    } else {
        state.client.clone()
    };
    let response = match client.get(url).headers(headers).send().await {
        Ok(response) => {
            if is_chatgpt {
                if let Some(aid) = current_account_id.as_deref() {
                    clear_proxy_node_failure(&state.store, Some(&state.app_handle), aid);
                }
            }
            response
        }
        Err(error) => {
            let err_str = error.to_string();
            if is_chatgpt && (error.is_connect() || error.is_timeout() || is_proxy_connect_error(&err_str)) {
                if let Some(aid) = current_account_id.as_deref() {
                    record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &err_str);
                }
            }
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("models upstream failed: {error}"),
            );
        }
    };
    let status = response.status();
    let raw = match response.bytes().await {
        Ok(raw) => raw,
        Err(error) => return error_response(StatusCode::BAD_GATEWAY, &error.to_string()),
    };
    if !status.is_success() {
        return Response::builder()
            .status(status.as_u16())
            .header("content-type", "application/json")
            .body(full_body(raw))
            .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "models upstream failed"));
    }
    let mut catalog: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(value) => value,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(full_body(raw))
                .unwrap()
        }
    };
    if has_antigravity_account(&state) {
        if let Some(models) = catalog
            .get_mut("models")
            .and_then(serde_json::Value::as_array_mut)
        {
            let template = models
                .iter()
                .find(|model| {
                    model.get("slug").and_then(serde_json::Value::as_str) == Some("gpt-5.6-luna")
                })
                .or_else(|| {
                    models
                        .iter()
                        .find(|model| model.get("upgrade").is_none_or(serde_json::Value::is_null))
                })
                .cloned()
                .or_else(|| models.first().cloned());
            let existing: std::collections::HashSet<String> = models
                .iter()
                .filter_map(|model| {
                    model
                        .get("slug")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .collect();
            let raw_models = antigravity_models_for_state(&state);
            let grouped = crate::antigravity::models::grouped_display_models(&raw_models);
            let visible: std::collections::HashSet<_> =
                grouped.iter().map(|model| model.id.clone()).collect();
            for model in grouped {
                if !existing.contains(&model.id) {
                    models.push(antigravity_codex_catalog_entry(&model, template.as_ref()));
                }
            }
            for model in raw_models
                .into_iter()
                .filter(|model| !visible.contains(&model.id))
            {
                if !existing.contains(&model.id) {
                    let mut entry = antigravity_codex_catalog_entry(&model, template.as_ref());
                    entry["visibility"] = serde_json::json!("hide");
                    models.push(entry);
                }
            }
        } else if let Some(models) = catalog
            .get_mut("data")
            .and_then(serde_json::Value::as_array_mut)
        {
            let existing: std::collections::HashSet<String> = models
                .iter()
                .filter_map(|model| {
                    model
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .collect();
            for model in crate::antigravity::models::grouped_display_models(
                &antigravity_models_for_state(&state),
            ) {
                if !existing.contains(&model.id) {
                    models.push(serde_json::json!({"id": model.id, "object": "model", "owned_by": "antigravity"}));
                }
            }
        }
    }
    let relay_models = state
        .store
        .lock()
        .map(|s| crate::relay_catalog::models(&s))
        .unwrap_or_default();
    let relay_aliases = state
        .store
        .lock()
        .map(|s| crate::relay_catalog::candidates(&s))
        .unwrap_or_default();
    if let Some(models) = catalog
        .get_mut("models")
        .and_then(serde_json::Value::as_array_mut)
    {
        let template = models.first().cloned();
        for model in &relay_models {
            if !models.iter().any(|entry| {
                entry.get("slug").and_then(serde_json::Value::as_str) == Some(model.slug.as_str())
            }) {
                models.push(crate::relay_catalog::catalog_entry(
                    model,
                    template.as_ref(),
                ));
            }
        }
        for model in &relay_aliases {
            if !models.iter().any(|entry| {
                entry.get("slug").and_then(serde_json::Value::as_str) == Some(model.slug.as_str())
            }) {
                let mut entry = crate::relay_catalog::catalog_entry(model, template.as_ref());
                entry["visibility"] = serde_json::json!("hide");
                models.push(entry);
            }
        }
    } else if let Some(models) = catalog
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
    {
        for model in &relay_models {
            models.push(
                serde_json::json!({"id":model.slug,"object":"model","owned_by":model.account_name}),
            );
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(full_body(Bytes::from(catalog.to_string())))
        .unwrap_or_else(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "models response build failed",
            )
        })
}

fn has_named_relay_models(state: &ProxyState) -> bool {
    state
        .store
        .lock()
        .map(|s| !crate::relay_catalog::models(&s).is_empty())
        .unwrap_or(false)
}

async fn handle_named_relay_response(
    state: Arc<ProxyState>,
    method: Method,
    path: &str,
    req_headers: hyper::HeaderMap,
    body: Bytes,
    slug: &str,
) -> Response<ProxyBody> {
    let path_only = path.split('?').next().unwrap_or("");
    let is_compact = is_responses_compact_path(path);
    if method != Method::POST || (!path_only.ends_with("/responses") && !is_compact) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Selected relay model requires the Responses API",
        );
    }
    let target = state.store.lock().ok().and_then(|s| {
        let model = crate::relay_catalog::resolve(&s, slug)?;
        let account = s.accounts.get(&model.account_id)?;
        Some((
            model,
            account.relay_base_url.clone()?,
            AccountStore::extract_access_token(&account.auth_json)?,
            account.relay_protocol_or_default().to_string(),
        ))
    });
    let Some((model, base, key, protocol)) = target else {
        // Never silently send a removed/disabled relay model to the ChatGPT account.
        return error_response(
            StatusCode::BAD_REQUEST,
            "Selected relay model is unavailable; check its account, API key and protocol",
        );
    };
    if protocol == "chat_completions" {
        if method != Method::POST || (!path.split('?').next().unwrap_or("").ends_with("/responses") && !is_compact) {
            return error_response(
                StatusCode::BAD_REQUEST,
                "Selected chat relay model requires the Responses API",
            );
        }
        let mut value: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("model".to_string(), serde_json::json!(model.upstream));
        }
        let body = match serde_json::to_vec(&value) {
            Ok(body) => Bytes::from(body),
            Err(error) => return error_response(StatusCode::BAD_REQUEST, &error.to_string()),
        };
        let Some(relay) = relay_route_for_account(&state, &model.account_id) else {
            return error_response(
                StatusCode::BAD_REQUEST,
                "Selected chat relay account unavailable",
            );
        };
        // body_for_routing 已经按原始 Content-Encoding 解压过；不要让下游
        // Chat Completions 翻译器看到 zstd/gzip 头后再次解压同一份 JSON。
        let mut relay_headers = req_headers;
        relay_headers.remove(hyper::header::CONTENT_ENCODING);
        relay_headers.remove(hyper::header::CONTENT_LENGTH);
        return handle_chat_completions_relay(
            state,
            relay,
            method,
            path.to_string(),
            relay_headers,
            body,
        )
        .await;
    }
    if method != Method::POST || !path.split('?').next().unwrap_or("").ends_with("/responses") {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Selected relay model requires the Responses API",
        );
    }
    // Fresh headers: do not leak a ChatGPT bearer, account id, cookies or private
    // routing headers to a third-party API. Native Responses body/events pass through.
    let response = match if is_compact {
        crate::relay_catalog::forward_native_compact(&state.client, &base, &key, &body, &model)
            .await
    } else {
        crate::relay_catalog::forward_native(&state.client, &base, &key, &body, &model).await
    } {
        Ok(response) => response,
        Err(error) => return error_response(StatusCode::BAD_GATEWAY, &error),
    };
    if response.status().is_success() {
        if let Ok(mut store) = state.store.lock() {
            if let Some(account) = store.accounts.get_mut(&model.account_id) {
                account.last_used = Some(Utc::now());
            }
            let _ = store.save();
        }
    }
    build_stream_response(response, None, None, None)
}

fn is_responses_compact_path(path: &str) -> bool {
    path.split('?')
        .next()
        .unwrap_or("")
        .ends_with("/responses/compact")
}

/// 取 store.current 的 Relay 路由信息（仅 Relay 类型；其它 None）。
fn current_relay_route(state: &ProxyState) -> Option<RelayRoute> {
    let store = state.store.lock().ok()?;
    let id = store
        .current
        .clone()
        .or_else(|| crate::relay_catalog::relay_only_account_id(&store))?;
    let acc = store.accounts.get(&id)?;
    if !acc.is_relay() {
        return None;
    }
    Some(RelayRoute {
        account_id: id,
        model_map: acc.relay_model_map.clone(),
        model_fallback: acc.relay_model_fallback.clone(),
        protocol: acc.relay_protocol_or_default().to_string(),
        api_key: AccountStore::extract_access_token(&acc.auth_json),
        base_url: acc.relay_base_url.clone(),
    })
}

/// 按 account_id 直接构造 RelayRoute（hard route 用，跳过 store.current 检查）。
fn relay_route_for_account(state: &ProxyState, account_id: &str) -> Option<RelayRoute> {
    let store = state.store.lock().ok()?;
    let acc = store.accounts.get(account_id)?;
    if !acc.is_relay() {
        return None;
    }
    Some(RelayRoute {
        account_id: account_id.to_string(),
        model_map: acc.relay_model_map.clone(),
        model_fallback: acc.relay_model_fallback.clone(),
        protocol: acc.relay_protocol_or_default().to_string(),
        api_key: AccountStore::extract_access_token(&acc.auth_json),
        base_url: acc.relay_base_url.clone(),
    })
}

/// 从请求 headers + body 提取 session_key，并查 enabled hard route。
/// 命中即记录 hit 并返回 (session_key, account_id)。
///
/// hyper::HeaderMap 跟 reqwest::header::HeaderMap 都是 http::HeaderMap 的别名，
/// 同类型直接传，不需要拷贝转换（之前转换可能因 HeaderName::from_bytes 验证规则
/// 把 codex 的 `session_id`（带 underscore）丢掉，导致路由命中失败）。
fn resolve_hard_route(
    state: &ProxyState,
    body: &[u8],
    headers: &hyper::HeaderMap,
) -> Option<(String, String)> {
    // 显式 fallback：先按 codex 实际发的 session_id / thread_id header 直接抠，
    // 跟 session_affinity 模块兼容（`hdr:` 前缀）。
    //
    // `x-pod-worker-route` 单独排在最前面：它是纯本地路由 key，跟
    // `session-id`/`thread-id` 这两个 pod-worker 也会发的"仿真展示"字段分开——
    // 展示字段每次请求都是新随机 UUID，如果混进这个候选列表且排在路由 key 前面，
    // 会先命中一个永远查不到路由的随机值，导致硬路由失效。
    let sk: Option<String> = (|| -> Option<String> {
        for name in &[
            "x-pod-worker-route",
            "session_id",
            "session-id",
            "x-session-id",
            "thread_id",
        ] {
            if let Some(v) = headers.get(*name).and_then(|v| v.to_str().ok()) {
                if !v.is_empty() {
                    return Some(format!("hdr:{v}"));
                }
            }
        }
        // fallback：还看 body（JSON prompt_cache_key / previous_response_id），
        // 走 session_affinity 已有逻辑
        crate::session_affinity::extract_session_key(body, headers)
    })();
    let sk = sk?;
    // 路由表里存的是 bare session UUID（不带 hdr: / pck: 前缀），lookup 要剥掉前缀
    let raw_session = sk
        .strip_prefix("hdr:")
        .or_else(|| sk.strip_prefix("pck:"))
        .or_else(|| sk.strip_prefix("prev:"))
        .unwrap_or(&sk)
        .to_string();
    let account_id = {
        let mut routes = SessionRoutesStore::lock(&state.session_routes);
        match routes.find_enabled_by_session(&raw_session) {
            Some(r) => {
                let aid = r.account_id.clone();
                let rid = r.id.clone();
                routes.record_hit(&rid);
                let _ = routes.save();
                aid
            }
            None => {
                return None;
            }
        }
    };
    let acc_name = state
        .store
        .lock()
        .ok()
        .and_then(|s| s.accounts.get(&account_id).map(|a| a.name.clone()))
        .unwrap_or_else(|| account_id.clone());
    println!(
        "[Proxy] Hard route hit: session={} → {} ({})",
        raw_session, account_id, acc_name
    );
    Some((sk, account_id))
}

/// 若 body 是 JSON 且含 `model` 字段，按 `map` / `fallback` 重写。
///
/// 优先级：map 命中 > fallback；都不命中或值跟原值相等 → 原样返回。
///
/// **幂等保证**：函数可能在请求生命周期里被调用多次（顶层 raw body 一次 + 解压
/// 后翻译器入口再一次）。如果当前 model 已经是 map 的某个 value（或正好等于
/// fallback），就跳过——避免出现"o1→deepseek-reasoner 之后再被 fallback 拉回
/// deepseek-chat"这种 double-rewrite 把 reasoner 模型偷偷换成 chat 的 bug。
fn rewrite_model_in_body(
    body: &Bytes,
    map: Option<&std::collections::HashMap<String, String>>,
    fallback: Option<&str>,
) -> Bytes {
    if map.map_or(true, |m| m.is_empty()) && fallback.is_none() {
        return body.clone();
    }
    let mut json: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return body.clone(), // 非 JSON 直接透传（流式上传等）
    };
    let original = match json.get("model").and_then(|v| v.as_str()) {
        Some(m) => m.to_string(),
        None => return body.clone(),
    };

    // 幂等：如果 original 已经是 map 的某个 target value，或就是 fallback，
    // 说明此前已经 rewrite 过；直接返回，不再二次替换。
    let already_target = map
        .map(|m| m.values().any(|v| v == &original))
        .unwrap_or(false)
        || fallback.map_or(false, |f| f == original);
    if already_target {
        return body.clone();
    }

    let target = map
        .and_then(|m| m.get(&original).cloned())
        .or_else(|| fallback.map(String::from));
    if let Some(t) = target {
        if t != original {
            println!("[Proxy] Relay model rewrite: {} → {}", original, t);
            json["model"] = serde_json::Value::String(t);
            return Bytes::from(serde_json::to_vec(&json).unwrap_or_else(|_| body.to_vec()));
        }
    }
    body.clone()
}

/// Normalize standard OpenAI Responses options for ChatGPT's Codex backend.
///
/// Pi and other OpenAI-compatible SDKs legitimately send optional public API
/// fields that `chatgpt.com/backend-api/codex/responses` does not currently
/// accept. They are transport hints rather than prompt content, so dropping
/// them keeps the request semantics and lets the backend apply its defaults.
/// OpenAI-key and third-party Relay requests must bypass this function.
fn normalize_chatgpt_responses_body(
    body: &Bytes,
    path_and_query: &str,
    headers: &reqwest::header::HeaderMap,
) -> Bytes {
    let path = path_and_query.split('?').next().unwrap_or(path_and_query);
    let pi_compat = headers
        .get("x-pi-agent-sdk")
        .and_then(|value| value.to_str().ok())
        .map(|value| value == "1")
        .unwrap_or(false);
    if !pi_compat || (path != "/v1/responses" && path != "/responses") {
        return body.clone();
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.clone();
    };
    let Some(object) = value.as_object_mut() else {
        return body.clone();
    };
    let mut changed = false;
    for key in [
        "max_output_tokens",
        "prompt_cache_retention",
        "prompt_cache_options",
    ] {
        changed |= object.remove(key).is_some();
    }
    if !changed {
        return body.clone();
    }
    serde_json::to_vec(&value)
        .map(Bytes::from)
        .unwrap_or_else(|_| body.clone())
}

// ────────────────────────────────────────────────────────────────
// 选号算法（复用 lib.rs 共享评分）
// ────────────────────────────────────────────────────────────────

enum PickResult {
    Found { id: String, token: String },
    Exhausted { earliest_reset: Option<i64> },
}

fn activate_priority_subscription(state: &ProxyState) {
    let target = state.store.lock().ok().and_then(|store| {
        let account = crate::priority_subscription_account(&store)?;
        (store.current.as_deref() != Some(account.id.as_str())
            && !is_in_cooldown(state, &account.id)).then(|| account.id.clone())
    });
    let Some(target) = target else { return; };
    let Some(_guard) = SwitchGuard::try_acquire(&state.switching) else { return; };
    if let Err(error) = do_switch(state, &target, SwitchReason::QuotaThreshold) {
        eprintln!("[Proxy] Priority account switch failed: {}", error);
    }
}

fn switch_credits_to_subscription(state: &ProxyState) -> bool {
    let target = state.store.lock().ok().and_then(|store| {
        let id = store.current.as_deref()?;
        crate::subscription_candidate_before_credits(&store, id)
    });
    let Some(target) = target else { return false; };
    let Some(_switch_guard) = SwitchGuard::try_acquire(&state.switching) else {
        return false;
    };
    let switched = do_switch(state, &target, SwitchReason::QuotaThreshold).is_ok();
    if switched {
        println!("[Proxy] 套餐额度优先：切离仅剩积分的账号");
    }
    switched
}

fn exhausted_current_candidate(store: &AccountStore) -> Option<(String, String)> {
    let current_id = store.current.as_ref()?;
    let current = store.accounts.get(current_id)?;
    if !current.is_openai_account() {
        return None;
    }
    let quota = current.cached_quota.as_ref()?;
    if quota.has_usable_quota()
        || quota
            .luna_reserve
            .as_ref()
            .is_some_and(|reserve| reserve.is_available_for(&reserve.normal_model_slug))
    {
        return None;
    }
    crate::score_candidate_accounts(store)
        .into_iter()
        .find_map(|(id, _, _)| {
            let account = store.accounts.get(&id)?;
            (account.is_openai_account()
                && AccountStore::extract_access_token(&account.auth_json).is_some()
                && account
                    .cached_quota
                    .as_ref()
                    .is_some_and(|q| q.has_usable_quota()))
            .then(|| (current_id.clone(), id))
        })
}

async fn recover_exhausted_current(state: &ProxyState) {
    let Some(_guard) = SwitchGuard::try_acquire(&state.switching) else {
        return;
    };
    let recovery = state.store.lock().ok().and_then(|store| {
        let (from, target) = exhausted_current_candidate(&store)?;
        Some((
            from,
            target,
            store.settings.remote_mode == "client" && !store.settings.client_owns_current,
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
            store.settings.remote_shared_secret.clone(),
        ))
    });
    let Some((from, target, remote_arbitrates, primary, fallback, secret)) = recovery else {
        return;
    };
    println!("[Proxy] 后台额度恢复：当前账号已耗尽，主动切号（无需新请求）");
    if remote_arbitrates && !secret.is_empty() {
        let remote = async {
            let base = crate::remote_client::resolve_base_url(&primary, &fallback).await?;
            let outcome =
                request_remote_quota_switch(&base, &secret, Some(&from), "quota_exhausted_watch")
                    .await?;
            let id = outcome
                .current
                .filter(|id| id != &from && !outcome.exhausted)
                .ok_or_else(|| "remote returned no replacement".to_string())?;
            tokio::time::timeout(
                REMOTE_SWITCH_TIMEOUT,
                adopt_remote_current(state, &base, &secret, &id),
            )
            .await
            .map_err(|_| "remote account adoption timed out".to_string())??;
            state.stats.auto_switches.fetch_add(1, Ordering::Relaxed);
            let _ = state
                .app_handle
                .emit("proxy-account-switched", &outcome.name.unwrap_or_default());
            Ok::<(), String>(())
        }
        .await;
        if remote.is_ok() {
            return;
        }
        eprintln!("[Proxy] 后台远端切号失败，尝试本地恢复: {:?}", remote.err());
    }
    // A manual/remote switch may have won during arbitration. Never overwrite it.
    let still_exhausted = state
        .store
        .lock()
        .ok()
        .and_then(|store| exhausted_current_candidate(&store))
        .is_some_and(|(current, candidate)| current == from && candidate == target);
    if still_exhausted {
        if let Err(error) = do_switch(state, &target, SwitchReason::QuotaThreshold) {
            eprintln!("[Proxy] 后台额度恢复失败: {}", error);
        }
    }
}

async fn recover_socket_quota_limit(state: &ProxyState, socket_id: Option<&str>) {
    let Some(failed_id) = socket_id else {
        eprintln!("[Proxy] WS 限额没有可验证的账号归属，不标记当前账号");
        return;
    };
    mark_account_quota_depleted(state, failed_id);
    let Some(_guard) = SwitchGuard::try_acquire(&state.switching) else {
        return;
    };
    let routing = state.store.lock().ok().and_then(|store| {
        (store.current.as_deref() == Some(failed_id)).then(|| {
            (
                store.settings.remote_mode == "client" && !store.settings.client_owns_current,
                store.settings.remote_server_url.clone(),
                store.settings.remote_server_url_fallback.clone(),
                store.settings.remote_shared_secret.clone(),
            )
        })
    });
    let Some((remote_arbitrates, primary, fallback, secret)) = routing else {
        return;
    };
    if remote_arbitrates && !secret.is_empty() {
        let remote = async {
            let base = crate::remote_client::resolve_base_url(&primary, &fallback).await?;
            let outcome =
                request_remote_quota_switch(&base, &secret, Some(failed_id), "http_429_ws").await?;
            let id = outcome
                .current
                .filter(|id| id != failed_id && !outcome.exhausted)
                .ok_or_else(|| "remote has no replacement".to_string())?;
            tokio::time::timeout(
                REMOTE_SWITCH_TIMEOUT,
                adopt_remote_current(state, &base, &secret, &id),
            )
            .await
            .map_err(|_| "remote WS adoption timed out".to_string())??;
            state.stats.auto_switches.fetch_add(1, Ordering::Relaxed);
            let _ = state
                .app_handle
                .emit("proxy-account-switched", &outcome.name.unwrap_or_default());
            println!("[Proxy] WS 限额已由 Server 切号并同步本机");
            Ok::<(), String>(())
        }
        .await;
        if remote.is_ok() {
            return;
        }
        eprintln!("[Proxy] WS 远端切号失败，尝试本地兜底: {:?}", remote.err());
    }
    let unchanged = state
        .store
        .lock()
        .ok()
        .is_some_and(|store| store.current.as_deref() == Some(failed_id));
    if unchanged {
        if let PickResult::Found { id, .. } = pick_next_account(state) {
            let _ = do_switch(state, &id, SwitchReason::WebSocketRateLimit);
        }
    }
}

/// `turn_rate_limit_exceeded`（"Codex is at capacity"）冷却时长：只是短时不选它，不标额度耗尽。
const TURN_RATE_LIMIT_COOLDOWN_SECS: i64 = 300;

fn is_turn_rate_limit(msg: &tungstenite::Message) -> bool {
    let tungstenite::Message::Text(t) = msg else {
        return false;
    };
    t.contains("turn_rate_limit_exceeded")
        && crate::concurrency::ws_error(t)
            .is_some_and(|(code, _)| code == "turn_rate_limit_exceeded")
}

/// 上游按账号限制开新轮次：短冷却该号并切到别的号，额度不动。
fn switch_on_turn_rate_limit(state: &ProxyState, socket_id: Option<&str>) {
    switch_away_briefly(state, socket_id, TURN_RATE_LIMIT_COOLDOWN_SECS, "turn_rate_limit_switch");
}

/// 短冷却某号并切到别的号，不动它的额度数据。`kind` 是日志里的事件类型。
fn switch_away_briefly(state: &ProxyState, socket_id: Option<&str>, cooldown_secs: i64, kind: &str) {
    let Some(failed_id) = socket_id else {
        return;
    };
    let until = Utc::now().timestamp() + cooldown_secs;
    if let Ok(mut cd) = state.quota_cooldown.lock() {
        let entry = cd.entry(failed_id.to_string()).or_insert(until);
        *entry = (*entry).max(until);
    }
    state.session_affinity.invalidate_account(failed_id);
    let Some(_guard) = SwitchGuard::try_acquire(&state.switching) else {
        return;
    };
    let unchanged = state
        .store
        .lock()
        .ok()
        .is_some_and(|store| store.current.as_deref() == Some(failed_id));
    if !unchanged {
        return;
    }
    let to = match pick_next_account(state) {
        PickResult::Found { id, .. } if id != failed_id => id,
        _ => {
            crate::concurrency::log_note(
                kind,
                serde_json::json!({ "from": failed_id, "to": null, "result": "no_candidate" }),
            );
            return;
        }
    };
    let result = do_switch(state, &to, SwitchReason::WebSocketRateLimit);
    println!("[Proxy] {}: switch {} -> {} ({:?})", kind, failed_id, to, result.is_ok());
    crate::concurrency::log_note(
        kind,
        serde_json::json!({
            "from": failed_id,
            "to": to,
            "result": if result.is_ok() { "switched" } else { "switch_failed" },
        }),
    );
}

fn socket_may_publish_quota(current: Option<&str>, socket: Option<&str>) -> bool {
    current.is_some() && current == socket
}

fn pick_next_account(state: &ProxyState) -> PickResult {
    let store = match state.store.lock() {
        Ok(s) => s,
        Err(_) => {
            return PickResult::Exhausted {
                earliest_reset: None,
            }
        }
    };

    let candidates = crate::score_candidate_accounts(&store);

    if candidates.is_empty() {
        let now = Utc::now().timestamp();
        let mut earliest: Option<i64> = None;
        // 只看真正耗尽的窗口：一个号 5h 有余量时它的周重置时间不是「恢复时间」。
        for account in store.accounts.values() {
            if let Some(q) = &account.cached_quota {
                let exhausted = [
                    (q.five_hour_left <= 0.0).then_some(q.five_hour_reset_at).flatten(),
                    (q.weekly_left <= 0.0).then_some(q.weekly_reset_at).flatten(),
                ];
                for r in exhausted.into_iter().flatten() {
                    if now < r {
                        earliest = Some(earliest.map_or(r, |e: i64| e.min(r)));
                    }
                }
            }
        }
        if let Ok(cd) = state.quota_cooldown.lock() {
            for &until in cd.values() {
                if now < until {
                    earliest = Some(earliest.map_or(until, |e: i64| e.min(until)));
                }
            }
        }
        return PickResult::Exhausted {
            earliest_reset: earliest,
        };
    }

    // 优先跳过刚撞过 429 的号（cached 5h% 不反映某些模型真实限额，靠冷却兜底）；
    // 若所有候选都在冷却期，退回原列表，别因冷却把池子饿空。
    let filtered: Vec<&(String, String, f64)> = candidates
        .iter()
        .filter(|(id, _, _)| !is_in_cooldown(state, id))
        .collect();
    let id = if filtered.is_empty() {
        &candidates[0].0
    } else {
        &filtered[0].0
    };
    if let Some(account) = store.accounts.get(id) {
        if let Some(token) = AccountStore::extract_access_token(&account.auth_json) {
            return PickResult::Found {
                id: id.clone(),
                token,
            };
        }
    }

    PickResult::Exhausted {
        earliest_reset: None,
    }
}

// ────────────────────────────────────────────────────────────────
// 预防性切号 / 封号检测 / 切号执行
// ────────────────────────────────────────────────────────────────

/// 阈值命中时，是否因当前号仍有活跃会话而推迟预切（以上下文为准，等 429 再切）。
fn threshold_defers_for_session(has_active_session: bool, switch_active_sessions: bool) -> bool {
    has_active_session && !switch_active_sessions
}

fn should_preemptive_switch(state: &ProxyState) -> bool {
    let store = match state.store.lock() {
        Ok(s) => s,
        Err(_) => return false,
    };

    let (t5h, tw, fg) = (
        store.settings.proxy_threshold_5h as f64,
        store.settings.proxy_threshold_weekly as f64,
        store.settings.proxy_free_guard as f64,
    );

    let current_id = match &store.current {
        Some(id) => id,
        None => return false,
    };

    // The anchor reserve ignores thresholds and active sessions: spending it would
    // lock Codex.app's composer until the anchor's window resets.
    if crate::anchor_text_reserve_reached(&store, current_id) {
        println!("[Proxy] 手机锚已到文本保留线，切走以保留其额度");
        return true;
    }

    if t5h == 0.0 && tw == 0.0 && fg == 0.0 {
        return false;
    }

    let account = match store.accounts.get(current_id) {
        Some(a) => a,
        None => return false,
    };

    // current 是 Relay 时，按设置决定是否允许预切走（401/429/quota 触发）
    if account.is_relay() && !store.settings.relay_auto_switch_out {
        return false;
    }

    if account.is_banned || account.is_token_invalid || account.is_logged_out {
        println!("[Proxy] 发现当前账号被封禁/失效/登出，触发预防性切号");
        return true;
    }

    // A manual priority spends the last subscription quota instead of switching early.
    if crate::priority_subscription_account(&store).is_some_and(|a| a.id == *current_id) {
        return false;
    }

    let quota = match account.cached_quota.as_ref() {
        Some(q) => q,
        None => return false,
    };

    let plan = quota.plan_type.to_lowercase();
    let is_free = plan == "free" || plan == "unknown";

    // 阈值命中前先看：当前号是否还有活跃 session affinity binding。
    // 有的话主动抢切会立刻让进行中的会话掉 prompt cache —— 这种"预防 429"的代价
    // 是 cache cold-start（write 1.25× + 下一轮 input 全价）。让请求自己撞 429
    // 再切才划算（撞 429 时 affinity 也会被 invalidate，行为一致），并且能榨出
    // 当前号最后那一点额度。
    let has_active_session = state.session_affinity.has_active_binding_to(current_id);
    let switch_active_sessions = store.settings.proxy_threshold_switch_active_sessions;
    let defer_for_session = || {
        if threshold_defers_for_session(has_active_session, switch_active_sessions) {
            return true;
        }
        if has_active_session {
            // 用户选择阈值优先：作废绑定，进行中的会话下一轮也换号。
            state.session_affinity.invalidate_account(current_id);
        }
        false
    };

    if is_free && fg > 0.0 && quota.five_hour_left < fg {
        if defer_for_session() {
            return false;
        }
        println!(
            "[Proxy] Free 保护线触发: {:.0}% < {:.0}%",
            quota.five_hour_left, fg
        );
        return true;
    }
    if t5h > 0.0 && quota.five_hour_left < t5h {
        if defer_for_session() {
            return false;
        }
        println!(
            "[Proxy] 5h 阈值触发: {:.0}% < {:.0}%",
            quota.five_hour_left, t5h
        );
        return true;
    }
    if tw > 0.0 && quota.weekly_left < tw {
        if defer_for_session() {
            return false;
        }
        println!("[Proxy] 周阈值触发: {:.0}% < {:.0}%", quota.weekly_left, tw);
        return true;
    }
    false
}

fn mark_current_banned(state: &ProxyState) {
    if let Ok(mut store) = state.store.lock() {
        if let Some(current_id) = store.current.clone() {
            // 顺便作废 session affinity 里指向该号的所有 binding
            state.session_affinity.invalidate_account(&current_id);
            if let Some(account) = store.accounts.get_mut(&current_id) {
                account.is_banned = true;
                let name = account.name.clone();
                let _ = store.save();
                println!("[Proxy] 账号 {} 已标记为封号", name);
                let _ = state.app_handle.emit("proxy-account-banned", &name);
                // macOS 系统通知（可配置）
                if cfg!(target_os = "macos") && store.settings.notify_on_switch {
                    let notify_name = name.clone();
                    std::thread::spawn(move || {
                        let _ = std::process::Command::new("osascript")
                            .arg("-e")
                            .arg(format!(
                                "display notification \"{}\" with title \"{}\" subtitle \"{}\"",
                                notify_name,
                                crate::i18n::APP_NAME,
                                crate::i18n::notification_account_banned_subtitle()
                            ))
                            .output();
                    });
                }
            }
        }
    }
}

/// Spark 模型 id（chat_inbound 已把所有 spark 别名归一到这个）。
const SPARK_MODEL_ID: &[u8] = b"gpt-5.3-codex-spark";

/// 请求是否针对 Spark 模型。Spark 是 **Pro 专属的独立子限额**（accounts.json
/// cached_quota.spark），跟基础 5h/周额度是两个池子；gpt-5.5 等走的是基础额度。
/// 所以 Spark 请求 429 只代表 Spark 耗尽，**绝不能据此判定整个账号没额度而切号**——
/// 否则会把同账号上正常的 gpt-5.5 会话一起踢到没额度的号上（用户报的"任务停"根因）。
/// 直接扫 body 里的精确模型 id（chat_inbound 已归一），不解析大 body。
fn request_is_spark_model(body: &[u8]) -> bool {
    body.len() >= SPARK_MODEL_ID.len()
        && body
            .windows(SPARK_MODEL_ID.len())
            .any(|w| w == SPARK_MODEL_ID)
}

fn current_has_luna_reserve_for_request(state: &ProxyState, body: &[u8]) -> bool {
    let Some(model) = request_model(body) else {
        return false;
    };
    let Ok(store) = state.store.lock() else {
        return false;
    };
    let Some(current_id) = store.current.as_deref() else {
        return false;
    };
    store
        .accounts
        .get(current_id)
        .and_then(|account| account.cached_quota.as_ref())
        .and_then(|quota| quota.luna_reserve.as_ref())
        .is_some_and(|reserve| reserve.is_available_for(&model))
}

fn current_has_luna_reserve(state: &ProxyState) -> bool {
    let Ok(store) = state.store.lock() else {
        return false;
    };
    let Some(current_id) = store.current.as_deref() else {
        return false;
    };
    store
        .accounts
        .get(current_id)
        .and_then(|account| account.cached_quota.as_ref())
        .and_then(|quota| quota.luna_reserve.as_ref())
        .is_some_and(|reserve| reserve.is_available_for("gpt-5.6-luna"))
}

fn mark_account_luna_reserve_depleted(state: &ProxyState, account_id: &str) {
    if let Ok(mut store) = state.store.lock() {
        if let Some(reserve) = store
            .accounts
            .get_mut(account_id)
            .and_then(|account| account.cached_quota.as_mut())
            .and_then(|quota| quota.luna_reserve.as_mut())
        {
            reserve.limit_reached = true;
            reserve.used_percent = 100;
            let _ = store.save();
        }
    }
}

/// 429 冷却时长（秒）：撞限额后多久内不再选中该号。10min 足以打断「5min 额度刷新
/// 把 cached 重置 → 立刻又选中 → 又 429」的来回切号；真没额度的号 10min 后再试也无妨。
const QUOTA_COOLDOWN_SECS: i64 = 600;

/// 把某号加入 429 冷却。
fn cooldown_account(state: &ProxyState, account_id: &str) {
    let until = Utc::now().timestamp() + QUOTA_COOLDOWN_SECS;
    if let Ok(mut cd) = state.quota_cooldown.lock() {
        cd.insert(account_id.to_string(), until);
    }
}

/// 该号当前是否在 429 冷却期内（顺便清掉过期项）。
fn is_in_cooldown(state: &ProxyState, account_id: &str) -> bool {
    let now = Utc::now().timestamp();
    if let Ok(mut cd) = state.quota_cooldown.lock() {
        cd.retain(|_, &mut until| until > now);
        return cd.get(account_id).map(|&u| u > now).unwrap_or(false);
    }
    false
}

/// 429 后标记某号 5h 额度耗尽 + 冷却它。
/// 注意：**每个号(每个 seat/登录)是独立额度**——即使同一 chatgpt_account_id(同团队 workspace)
/// 也是各算各的。所以冷却只针对当前这个号，绝不按 account_id 连坐冷却别的 seat。
fn mark_account_quota_depleted(state: &ProxyState, account_id: &str) {
    state.session_affinity.invalidate_account(account_id);
    cooldown_account(state, account_id);
    if let Ok(mut store) = state.store.lock() {
        if let Some(account) = store.accounts.get_mut(account_id) {
            if let Some(ref mut q) = account.cached_quota {
                q.five_hour_left = 0.0;
            }
            let _ = store.save();
        }
    }
}

fn mark_current_quota_depleted(state: &ProxyState) {
    let current_id = match state.store.lock() {
        Ok(s) => s.current.clone(),
        Err(_) => None,
    };
    let Some(current_id) = current_id else {
        return;
    };
    state.session_affinity.invalidate_account(&current_id);
    cooldown_account(state, &current_id);
    if let Ok(mut store) = state.store.lock() {
        if let Some(account) = store.accounts.get_mut(&current_id) {
            if let Some(ref mut q) = account.cached_quota {
                q.five_hour_left = 0.0;
            }
            let _ = store.save();
        }
    }
}

// ────────────────────────────────────────────────────────────────
// 429 分类：不是每个 429 都等于「这个号额度用完」。
// 上游明确给出 resets_at / resets_in_seconds 才是真额度耗尽（冷却到那个时间并标 0）；
// 只有 retry-after 或什么都没有的，是短时限流或某接口（如生图）的单独限制——只冷却，
// 不改 cached 额度，免得一个短暂 429 把整个号在额度刷新前判死，造成「池子全部耗尽」的假象。
// ────────────────────────────────────────────────────────────────

/// 上游 429 响应里读到的限额信息。
#[derive(Debug, Default, Clone)]
struct RateLimit429Info {
    /// 恢复时间（unix 秒），已过滤为未来 7 天内。
    reset_at: Option<i64>,
    /// reset_at 是否来自 body 的额度字段（resets_at / resets_in_seconds）。
    quota_reset: bool,
    /// 上游错误码 / 类型（诊断用）。
    code: Option<String>,
}

const MAX_429_COOLDOWN_SECS: i64 = 7 * 24 * 3600;
const MIN_429_COOLDOWN_SECS: i64 = 60;

fn find_json_key<'a>(v: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    match v {
        serde_json::Value::Object(m) => m
            .get(key)
            .or_else(|| m.values().find_map(|x| find_json_key(x, key))),
        serde_json::Value::Array(a) => a.iter().find_map(|x| find_json_key(x, key)),
        _ => None,
    }
}

fn json_i64(v: &serde_json::Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn parse_429_info(body: &[u8], headers: Option<&reqwest::header::HeaderMap>) -> RateLimit429Info {
    let now = Utc::now().timestamp();
    let mut info = RateLimit429Info::default();
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        info.code = ["code", "type"]
            .iter()
            .find_map(|k| find_json_key(&v, k).and_then(|x| x.as_str()))
            .map(|s| s.to_string());
        if let Some(at) = find_json_key(&v, "resets_at").and_then(json_i64) {
            info.reset_at = Some(at);
            info.quota_reset = true;
        } else if let Some(secs) = find_json_key(&v, "resets_in_seconds").and_then(json_i64) {
            info.reset_at = Some(now + secs);
            info.quota_reset = true;
        }
    }
    if info.reset_at.is_none() {
        if let Some(secs) = headers
            .and_then(|h| h.get("retry-after"))
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
        {
            info.reset_at = Some(now + secs);
        }
    }
    if !info
        .reset_at
        .is_some_and(|t| t > now && t <= now + MAX_429_COOLDOWN_SECS)
    {
        info.reset_at = None;
        info.quota_reset = false;
    }
    info
}

fn account_label(state: &ProxyState, account_id: &str) -> String {
    state
        .store
        .lock()
        .ok()
        .and_then(|s| s.accounts.get(account_id).map(|a| a.name.clone()))
        .unwrap_or_else(|| account_id.to_string())
}

/// 把 429 的来龙去脉打进日志：哪个号、哪个接口、上游怎么说。不记录请求体和凭据。
fn log_429_detail(
    site: &str,
    path: &str,
    account: &str,
    body: &[u8],
    headers: Option<&reqwest::header::HeaderMap>,
    info: &RateLimit429Info,
) {
    let excerpt: String = String::from_utf8_lossy(body)
        .chars()
        .take(400)
        .collect::<String>()
        .replace(['\n', '\r'], " ");
    let hdrs = headers
        .map(|h| {
            h.iter()
                .filter(|(k, _)| {
                    let k = k.as_str();
                    k == "retry-after" || k.starts_with("x-ratelimit") || k.starts_with("x-codex")
                })
                .map(|(k, v)| format!("{}={}", k, v.to_str().unwrap_or("?")))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    println!(
        "[429Detail] site={} path={} account={} code={:?} reset_at={:?} quota_reset={} headers=[{}] body={}",
        site, path, account, info.code, info.reset_at, info.quota_reset, hdrs, excerpt
    );
}

/// 按 429 的实际类型处理：真额度耗尽 → 冷却到恢复时间并标 0；其他 → 只短冷却。
fn mark_account_rate_limited(state: &ProxyState, account_id: &str, info: &RateLimit429Info) {
    state.session_affinity.invalidate_account(account_id);
    let now = Utc::now().timestamp();
    let until = match info.reset_at {
        Some(t) => t.max(now + MIN_429_COOLDOWN_SECS),
        None => now + QUOTA_COOLDOWN_SECS,
    };
    if let Ok(mut cd) = state.quota_cooldown.lock() {
        cd.insert(account_id.to_string(), until);
    }
    if info.quota_reset {
        if let Ok(mut store) = state.store.lock() {
            if let Some(account) = store.accounts.get_mut(account_id) {
                if let Some(ref mut q) = account.cached_quota {
                    q.five_hour_left = 0.0;
                }
                let _ = store.save();
            }
        }
        println!(
            "[Proxy] 429 为额度耗尽，{} 冷却至 {}",
            account_id,
            until
        );
    } else {
        println!(
            "[Proxy] 429 无额度恢复时间（短时限流或接口单独限制），{} 仅冷却 {}s，不标额度耗尽",
            account_id,
            until - now
        );
    }
}

/// 后台拉一次 /wham/usage 把 used_percent 写进 quota-snapshots.jsonl。
/// info 为 None（Relay / 没拿到 access_token / 等）则跳过。
fn spawn_quota_snapshot(
    info: Option<(String, String, Option<String>, Option<String>, String)>,
    trigger: &'static str,
) {
    let (store_id, access_token, chatgpt_account_id, refresh_token, email) = match info {
        Some(x) => x,
        None => return,
    };
    tauri::async_runtime::spawn(async move {
        match crate::usage::UsageFetcher::fetch_usage_direct(
            access_token,
            chatgpt_account_id,
            refresh_token,
            false,
            Some(store_id.to_string()),
        )
        .await
        {
            Ok((usage, _)) => {
                let snap = crate::quota_snapshot::QuotaSnapshot {
                    ts: chrono::Utc::now(),
                    account_id: store_id,
                    email,
                    plan_type: usage.plan_type,
                    five_hour_used_pct: usage.five_hour_used,
                    weekly_used_pct: usage.weekly_used,
                    five_hour_reset_at: usage.five_hour_reset_at,
                    weekly_reset_at: usage.weekly_reset_at,
                    trigger: trigger.to_string(),
                };
                crate::quota_snapshot::append(&snap);
            }
            Err(e) => {
                println!(
                    "[QuotaSnap] {} 抓取失败（trigger={}）: {}",
                    store_id, trigger, e
                );
            }
        }
    });
}

fn do_switch(state: &ProxyState, new_id: &str, reason: SwitchReason) -> Result<(), String> {
    let mut store = state.store.lock().map_err(|e| e.to_string())?;

    // 记录切号前的账号信息
    let from_name = store
        .current
        .as_ref()
        .and_then(|id| store.accounts.get(id))
        .map(|a| a.name.clone());
    let from_quota = store
        .current
        .as_ref()
        .and_then(|id| store.accounts.get(id))
        .and_then(|a| a.cached_quota.as_ref())
        .map(|q| q.five_hour_left);

    // 抓 quota 快照需要的字段（必须在 switch_to 改 store.current 之前取，
    // 否则就拿不到 from 号了）。Relay 号跳过，因为 /wham/usage 不接受其 token。
    let from_fetch_info = store.current.as_ref().and_then(|id| {
        let acc = store.accounts.get(id)?;
        if acc.is_relay() {
            return None;
        }
        let at = crate::account::AccountStore::extract_access_token(&acc.auth_json)?;
        let aid = crate::account::AccountStore::extract_account_id(&acc.auth_json);
        let rt = acc.refresh_token.clone();
        let email = crate::account::AccountStore::extract_email(&acc.auth_json)
            .unwrap_or_else(|| acc.name.clone());
        Some((id.clone(), at, aid, rt, email))
    });
    let to_fetch_info = {
        let acc = store.accounts.get(new_id);
        match acc {
            Some(a) if !a.is_relay() => {
                let at = crate::account::AccountStore::extract_access_token(&a.auth_json);
                let aid = crate::account::AccountStore::extract_account_id(&a.auth_json);
                let rt = a.refresh_token.clone();
                let email = crate::account::AccountStore::extract_email(&a.auth_json)
                    .unwrap_or_else(|| a.name.clone());
                at.map(|at| (new_id.to_string(), at, aid, rt, email))
            }
            _ => None,
        }
    };

    // 代理内部切号：按 switch_mode 决定 hot/cold。proxy 在跑时 hot 完全够 ——
    // 因为 codex（CLI / App 内置二进制）走 OPENAI_BASE_URL=proxy，每次请求 proxy
    // 注入 store.current 的 token，codex 永远拿到 200，不触发 UnauthorizedRecovery。
    // disk auth.json 跟 store 不一致只是"UI 显眼"，不影响 codex 实际工作。
    let hot = crate::account::should_hot_switch(&store.settings, true);
    store.switch_to(new_id, hot)?;
    store.save()?;
    // 切号后远端 token 缓存作废，下一次请求重新拉
    invalidate_remote_token_cache();

    let to_name = store
        .accounts
        .get(new_id)
        .map(|a| a.name.clone())
        .unwrap_or_default();
    let to_quota = store
        .accounts
        .get(new_id)
        .and_then(|a| a.cached_quota.as_ref())
        .map(|q| q.five_hour_left);

    println!("[Proxy] 自动切号 → {} ({})", to_name, reason);

    // 记录切号日志
    state.switch_logger.log_switch(
        from_name.clone(),
        to_name.clone(),
        reason,
        from_quota,
        to_quota,
    );

    state.stats.auto_switches.fetch_add(1, Ordering::Relaxed);
    // 注意：do_switch 这里**不再**广播 ws_disconnect。
    // 理由：notify_waiters 会把所有并发 WS bridge 一口气全炸断（不区分账号），
    // 但实际"该断的"那条 bridge 自己在 detect_ws_rate_limit/banned 里就 send 了
    // Close 帧；其他 bridge 用的是别的号、跟本次切号无关，被殃及只会让 codex
    // 看到 "websocket closed by server before response.completed" + Reconnecting。
    // 手动切号（lib.rs::switch_account）依然 notify，那是用户期望立即生效。
    let _ = state.app_handle.emit("proxy-account-switched", &to_name);
    let _ = state.app_handle.emit("accounts-updated", ());

    // 读取通知设置
    let notify_enabled = store.settings.notify_on_switch;
    let inject_enabled = store.settings.inject_switch_message;
    // 本机自动切号同步给 Server，避免快速同步又采纳远端旧 current。
    let solo_push = if store.settings.remote_mode == "client"
        && !store.settings.remote_shared_secret.is_empty()
    {
        Some((
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
            store.settings.remote_shared_secret.clone(),
            new_id.to_string(),
            !store.settings.client_owns_current,
        ))
    } else {
        None
    };

    drop(store); // 释放锁

    // Quota 快照：切走前的 from + 切到后的 to，两个时间点的 used_percent 让
    // get_plan_capacity_estimates 能反推 Plan 配额（详见 quota_snapshot.rs）。
    spawn_quota_snapshot(from_fetch_info, "switch_out");
    spawn_quota_snapshot(to_fetch_info, "switch_in");

    if let Some((primary, fallback, secret, nid, apply_to_disk)) = solo_push {
        tauri::async_runtime::spawn(async move {
            match crate::remote_client::resolve_base_url(&primary, &fallback).await {
                Ok(base) => {
                    // Client 跟随远端时同步其 disk；自主 current 模式仅归档。
                    if let Err(e) =
                        crate::remote_client::push_solo_switch(&base, &secret, &nid, apply_to_disk).await
                    {
                        eprintln!("[Solo] 自动切号后 push Server 失败: {}", e);
                    }
                }
                Err(e) => eprintln!("[Solo] Server 不可达，自动切号未同步: {}", e),
            }
        });
    }

    // macOS 系统通知（可配置）
    if cfg!(target_os = "macos") && notify_enabled {
        let from = from_name.unwrap_or_else(|| "无".to_string());
        let notify_msg = format!("{} → {}", from, to_name);
        std::thread::spawn(move || {
            let _ = std::process::Command::new("osascript")
                .arg("-e")
                .arg(format!(
                    "display notification \"{}\" with title \"{}\" subtitle \"{}\"",
                    notify_msg,
                    crate::i18n::APP_NAME,
                    crate::i18n::notification_auto_switch_subtitle()
                ))
                .output();
        });
    }

    // 注入 WebSocket 消息标记（可配置，实验性）
    if inject_enabled {
        PENDING_INJECT_MSG.lock().ok().map(|mut msg| {
            *msg = Some(crate::i18n::injected_switch_message(&to_name));
        });
    }

    Ok(())
}

// ────────────────────────────────────────────────────────────────
// 核心请求处理
// ────────────────────────────────────────────────────────────────

/// Worker 显式声明"这一条请求跟随 current"的标记 header。
///
/// 只认这一个名字、只认值 `1`。**不看 User-Agent、不看模型名** —— Harness、pi
/// sidecar 和 glance 打的是同一个 endpoint，UA 和模型都会漂（Harness 的 UA 由
/// `dsh-llm` 的 attribution 固定，glance 用的是 OpenAI SDK 默认 UA，两边都可能
/// 随版本变），拿它们做判据等于把路由押在一个没人维护的字符串上。
/// 本地专用，`handle_chat_inbound` 自己从零构造出站 header，绝不外泄到 chatgpt.com。
const WORKER_FOLLOW_CURRENT_HEADER: &str = "x-pod-worker-follow-current";
const WORKER_ROUTE_HEADER: &str = "x-pod-worker-route";
const TURN_STATE_HEADER: &str = "x-codex-turn-state";

/// `chat/completions` 入站选中的账号来源。决定 401 时怎么处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatInboundPick {
    /// 显式 Worker 标记 → `store.current`。401 只刷新 current 再用 current 重试，
    /// 永不切号、永不去刷别的账号。
    FollowCurrent,
    /// 用户主动定义的硬路由（`session_routes`）。严格模式：401 原样透回。
    HardRoute,
    /// 历史行为：第一个 plan=pro 的非 Relay 账号（glance 的 Spark 通道）。
    /// 只用于 Pro 专属模型（Spark）。
    SparkPro,
    /// 未带标记、且模型不要求 Pro：走普通账号池的 current，429 时可切号。
    /// 否则所有未标记流量都会钉在第一个 Pro 号上，它一耗尽就全部 429。
    PoolCurrent,
}

/// 请求是否带了 Worker 跟随标记。
///
/// 值必须精确等于 `1`（去掉首尾空白后）。空值、`0`、`true` 都不算 —— 一个模糊
/// 匹配的标记跟按 UA 猜没有本质区别。
fn wants_worker_current(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(WORKER_FOLLOW_CURRENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

/// Select the stable key used only for local worker turn-state replay.
/// Ordinary Codex traffic never enters this path, even when it carries the
/// same session headers.
fn worker_turn_state_cache_key(headers: &hyper::HeaderMap) -> Option<String> {
    let route_marker = headers
        .get(WORKER_ROUTE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if route_marker.is_none() && !wants_worker_current(headers) {
        return None;
    }

    for name in ["session-id", "thread-id", WORKER_ROUTE_HEADER] {
        if let Some(value) = headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_string());
        }
    }
    None
}

fn replayable_worker_turn_state_key(headers: &hyper::HeaderMap) -> Option<String> {
    if headers.contains_key(TURN_STATE_HEADER) {
        return None;
    }
    worker_turn_state_cache_key(headers)
}

fn inject_cached_turn_state(
    headers: &mut reqwest::header::HeaderMap,
    monitor: &TurnStateMonitor,
    cache_key: Option<&str>,
    account_id: &str,
) {
    if headers.contains_key(TURN_STATE_HEADER) {
        return;
    }
    let Some(value) = cache_key.and_then(|key| monitor.lookup(key, account_id)) else {
        return;
    };
    if let Ok(value) = reqwest::header::HeaderValue::from_str(&value) {
        headers.insert(
            reqwest::header::HeaderName::from_static(TURN_STATE_HEADER),
            value,
        );
    }
}

/// `chat/completions` 入站选号的纯决策。
///
/// 抽成纯函数是为了能脱离 `ProxyState` 单测：调用方负责把 store 快照
/// （`current` / `spark_pro`）和硬路由结果喂进来，这里只做优先级判定。
///
/// 优先级：硬路由 > （带标记时）current > pro 扫描。
/// **没带标记时这个函数只可能返回 `SparkPro`**，即 glance 走的还是原来那条路。
fn decide_chat_inbound_pick(
    worker_follow_current: bool,
    hard_routed: Option<&str>,
    current: Option<&str>,
    spark_pro: Option<&str>,
    requires_pro: bool,
) -> Option<(String, ChatInboundPick)> {
    if worker_follow_current {
        if let Some(id) = hard_routed {
            return Some((id.to_string(), ChatInboundPick::HardRoute));
        }
        if let Some(id) = current {
            return Some((id.to_string(), ChatInboundPick::FollowCurrent));
        }
    }
    if !requires_pro {
        if let Some(id) = current {
            return Some((id.to_string(), ChatInboundPick::PoolCurrent));
        }
    }
    spark_pro.map(|id| (id.to_string(), ChatInboundPick::SparkPro))
}

/// Only Pro-exclusive models need the Pro scan; the rest are served by any plan.
fn chat_model_requires_pro(model: &str) -> bool {
    model.as_bytes() == SPARK_MODEL_ID
}

/// 一条 `chat/completions` 入站请求最多允许因 429 切几次号。
///
/// 只有 FollowCurrent 有预算：Worker 明确要求"跟随 current"，切 `store.current`
/// 之后它下一轮自然跟到新号；SparkPro 是 glance 的通道、HardRoute 是用户点名的
/// 账号，替它们换号都会让调用方拿到一个它没要的账号。
///
/// 2 而不是 1：3022 撞限额时池子里有 5 个号，一次只够跳过一个刚耗尽的号。
fn quota_switch_budget(pick: ChatInboundPick) -> u32 {
    match pick {
        ChatInboundPick::FollowCurrent | ChatInboundPick::PoolCurrent => 2,
        ChatInboundPick::HardRoute | ChatInboundPick::SparkPro => 0,
    }
}

/// 同一个号连续多少次「重试后仍为空」就判定它文本坏了、把 current 切走。
///
/// 12-03：07471f3d 被一次 429 自动切成 current 后，文本请求 100% 回空响应
/// （3 小时 ~1500 次、成功 0 次），但空响应不触发切号，它就一直占着 current，
/// OMS 质检全压在它身上排队。
const EMPTY_SWITCH_THRESHOLD: u32 = 5;
/// 判坏的号冷却多久，期间不会被选回来。
const EMPTY_COOLDOWN_SECS: i64 = 30 * 60;
/// 流内 `server_is_overloaded` / `at capacity` 触发后的默认短冷却时长（3 分钟，阶梯上限 15 分钟）。
const SERVER_OVERLOADED_COOLDOWN_SECS: i64 = 3 * 60;
/// 两次「空响应切号」之间的最小间隔：线路或上游整体出空时，不把整个号池轮一遍。
const EMPTY_SWITCH_MIN_GAP_SECS: i64 = 300;

#[derive(Default)]
struct EmptyStreaks {
    counts: std::collections::HashMap<String, u32>,
    last_switch: i64,
}

impl EmptyStreaks {
    /// 有输出：清零这个号的连续空响应。
    fn ok(&mut self, account_id: &str) {
        self.counts.remove(account_id);
    }

    /// 重试后仍为空：累加；到阈值且距上次空响应切号够久时返回 true（并占用这次切号）。
    fn empty(&mut self, account_id: &str, now: i64) -> bool {
        let n = self.counts.entry(account_id.to_string()).or_insert(0);
        *n += 1;
        if *n < EMPTY_SWITCH_THRESHOLD || now - self.last_switch < EMPTY_SWITCH_MIN_GAP_SECS {
            return false;
        }
        self.counts.remove(account_id);
        self.last_switch = now;
        true
    }
}

fn empty_streaks() -> &'static Mutex<EmptyStreaks> {
    static S: std::sync::OnceLock<Mutex<EmptyStreaks>> = std::sync::OnceLock::new();
    S.get_or_init(|| Mutex::new(EmptyStreaks::default()))
}

/// 记录上游空响应时只保留有限文本，并移除认证 token，避免把凭据带入 proxy.log。
fn redact_upstream(raw: &str, token: &str) -> String {
    static SECRETS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(?:bearer\s+[^\s"\\]+|(?:access_token|refresh_token|id_token|api_key|authorization)["\s:=]+[^"\s,}]+|sk-[a-zA-Z0-9_-]+|eyJ[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]+)"#).unwrap()
    });
    let redacted = if token.is_empty() { raw.to_owned() } else { raw.replace(token, "[REDACTED_TOKEN]") };
    SECRETS.replace_all(&redacted, "[REDACTED_TOKEN]").into_owned()
}

fn upstream_preview(raw: &str, token: &str) -> String {
    redact_upstream(raw, token).chars().take(300).collect()
}

/// Last part of an upstream body: shows how an "empty" stream actually ended.
fn upstream_tail(raw: &str, token: &str) -> String {
    let redacted = redact_upstream(raw, token);
    let chars: Vec<char> = redacted.chars().collect();
    chars[chars.len().saturating_sub(600)..].iter().collect()
}

/// SSE event names with counts, in first-seen order (no payloads).
fn upstream_event_summary(raw: &str) -> String {
    let mut seen: Vec<(String, usize)> = Vec::new();
    for name in raw.lines().filter_map(|l| l.strip_prefix("event:")).map(str::trim) {
        match seen.iter_mut().find(|(n, _)| n == name) {
            Some((_, count)) => *count += 1,
            None => seen.push((name.to_string(), 1)),
        }
    }
    seen.iter().map(|(n, c)| format!("{n}x{c}")).collect::<Vec<_>>().join(",")
}

/// `error` / `response.failed` events from an upstream SSE body, reduced to what
/// says why the request was rejected (code / type / message / param / status).
/// The tail alone cannot show this: `response.failed` echoes the whole request
/// config after its `error` field, so the reason falls outside the last 600 chars.
fn upstream_error_events(raw: &str, token: &str) -> Vec<serde_json::Value> {
    fn text(v: &serde_json::Value, key: &str, token: &str) -> serde_json::Value {
        match v.get(key) {
            Some(serde_json::Value::String(s)) => {
                serde_json::Value::String(redact_upstream(s, token).chars().take(500).collect())
            }
            Some(other) if !other.is_null() => other.clone(),
            _ => serde_json::Value::Null,
        }
    }
    let mut out = Vec::new();
    for payload in raw.lines().filter_map(|l| l.trim_start().strip_prefix("data:")).map(str::trim) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else { continue };
        let (event, err, extra) = match v.get("type").and_then(|t| t.as_str()) {
            // 两种形态都见过：字段在顶层，或包在 `error` 对象里。
            Some("error") => ("error", v.get("error").filter(|e| e.is_object()).unwrap_or(&v), None),
            Some(kind @ ("response.failed" | "response.incomplete")) => {
                let resp = &v["response"];
                (kind, &resp["error"], Some(resp))
            }
            _ => continue,
        };
        let mut entry = serde_json::json!({
            "event": event,
            "code": text(err, "code", token),
            "type": text(err, "type", token),
            "message": text(err, "message", token),
            "param": text(err, "param", token),
        });
        if let Some(resp) = extra {
            entry["status"] = text(resp, "status", token);
            entry["incomplete_details"] = resp.get("incomplete_details").cloned().unwrap_or_default();
        }
        out.push(entry);
    }
    out
}

fn chat_has_output(response: &serde_json::Value) -> bool {
    let msg = &response["choices"][0]["message"];
    msg.get("content").and_then(|v|v.as_str()).is_some_and(|s|!s.trim().is_empty())
        || msg.get("refusal").and_then(|v|v.as_str()).is_some_and(|s|!s.trim().is_empty())
        || msg.get("tool_calls").and_then(|v|v.as_array()).is_some_and(|v|!v.is_empty())
}

fn empty_chat_response(request_id: &str) -> Response<ProxyBody> {
    Response::builder().status(StatusCode::BAD_GATEWAY)
        .header("content-type", "application/json")
        .header("x-switcher-request-id", request_id)
        .body(full_body(Bytes::from(serde_json::json!({"error": {
            "type": "upstream_error", "code": "upstream_empty_response",
            "message": "Upstream returned no content after the allowed attempts.",
            "request_id": request_id,
        }}).to_string()))).unwrap()
}

/// OpenAI `chat/completions` 入站处理：翻成 codex `responses`，用一个账号打 ChatGPT
/// 上游，缓冲整条 SSE 后组装回单条 chat/completions JSON。
/// 供 glance 等 OpenAI 兼容客户端复用 ChatGPT 订阅里闲置的 Spark 额度。
///
/// 选号见 `decide_chat_inbound_pick`。Codex CLI/Desktop 到不了这个函数 —— 它走
/// `/v1/responses` + WS，被 `handle_request` 里的 path 守卫挡在外面，全仓库这个
/// 函数只有那一个调用点。
async fn handle_chat_inbound(
    state: Arc<ProxyState>,
    headers_in: &hyper::HeaderMap,
    body: &Bytes,
) -> Response<ProxyBody> {
    let chat: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, &format!("invalid JSON: {}", e)),
    };

    // 带 Worker 标记时才查硬路由：`resolve_hard_route` 会写 hit 计数并落盘，
    // 对没带标记的 glance 流量跑它既是行为变化也是无谓写盘。
    let worker_follow_current = wants_worker_current(headers_in);
    let hard_routed: Option<String> = if worker_follow_current {
        resolve_hard_route(&state, body, headers_in).map(|(_sk, aid)| aid)
    } else {
        None
    };

    // The target model decides whether the Pro scan is needed at all.
    let default_model = "gpt-5.3-codex-spark";
    let vision_model = crate::chat_inbound::configured_vision_model();
    let mut responses_body = crate::chat_inbound::chat_to_responses_with_vision_model(
        &chat,
        default_model,
        &vision_model,
    );
    let sid = uuid::Uuid::new_v4().to_string();
    if responses_body.get("prompt_cache_key").is_none() {
        responses_body["prompt_cache_key"] = serde_json::Value::String(sid.clone());
    }
    let model = responses_body
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or(default_model)
        .to_string();
    let requires_pro = chat_model_requires_pro(&model);
    if !requires_pro && hard_routed.is_none() {
        // Pool traffic must not spend a phone anchor at its text reserve either.
        let _ = leave_reserved_anchor(&state);
    }

    if let Some(resp) = text_pool_all_disabled_response(&state) {
        return resp;
    }

    // 选供号。带标记 → 硬路由 / current；未标记的普通模型 → 账号池 current；
    // 只有 Pro 专属模型（Spark）才扫第一个 plan=pro 的号。
    let (token, name, pick, mut account_id) = {
        let store = match state.store.lock() {
            Ok(s) => s,
            Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        };
        let mut spark_pro: Option<String> = None;
        for (id, acc) in store.accounts.iter() {
            if acc.is_relay() || !acc.text_auto_switch_enabled {
                continue;
            }
            let plan = acc
                .cached_quota
                .as_ref()
                .map(|q| q.plan_type.to_lowercase())
                .unwrap_or_default();
            if plan == "pro" && AccountStore::extract_access_token(&acc.auth_json).is_some() {
                spark_pro = Some(id.clone());
                break;
            }
        }
        let decided = decide_chat_inbound_pick(
            worker_follow_current,
            hard_routed.as_deref(),
            store.current.as_deref(),
            spark_pro.as_deref(),
            requires_pro,
        );
        let Some((account_id, pick)) = decided else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "没有可用的 Pro 账号（chat 入站/Spark 需要一个 plan=pro 的账号；先刷新一次该号配额）",
            );
        };
        // current / 硬路由账号可能缺 access_token（刚导入、被清过），这跟"没有 Pro 号"
        // 不是一回事，报错要分开说，否则运维会去刷一个根本没被选中的账号的配额。
        let Some(acc) = store.accounts.get(&account_id) else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("chat 入站选中的账号不存在: {}", account_id),
            );
        };
        let Some(tok) = AccountStore::extract_access_token(&acc.auth_json) else {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("chat 入站选中的账号缺 access_token: {}", acc.name),
            );
        };
        (tok, acc.name.clone(), pick, account_id)
    };

    let want_stream = chat
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_tools = chat
        .get("tools")
        .and_then(|v| v.as_array())
        .is_some_and(|tools| !tools.is_empty());
    let image_count = chat
        .get("messages")
        .and_then(|v| v.as_array())
        .map(|messages| {
            messages
                .iter()
                .map(|message| {
                    message
                        .get("content")
                        .and_then(|content| content.as_array())
                        .map(|parts| {
                            parts
                                .iter()
                                .filter(|part| {
                                    matches!(
                                        part.get("type").and_then(|v| v.as_str()),
                                        Some("image_url" | "input_image")
                                    )
                                })
                                .count()
                        })
                        .unwrap_or(0)
                })
                .sum::<usize>()
        })
        .unwrap_or(0);
    let pick_label = match pick {
        ChatInboundPick::FollowCurrent => "current(worker)",
        ChatInboundPick::HardRoute => "hard-route(worker)",
        ChatInboundPick::SparkPro => "pro-scan",
        ChatInboundPick::PoolCurrent => "pool",
    };
    println!(
        "[ChatInbound] 账号={} model={} 选号={}",
        name, model, pick_label
    );

    let body_bytes = match serde_json::to_vec(&responses_body) {
        Ok(v) => Bytes::from(v),
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::HOST,
        reqwest::header::HeaderValue::from_static("chatgpt.com"),
    );
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(crate::codex_ua::codex_user_agent()),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static("openai-beta"),
        reqwest::header::HeaderValue::from_static("responses=experimental"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static("originator"),
        reqwest::header::HeaderValue::from_static(crate::codex_ua::CODEX_ORIGINATOR),
    );
    if let Ok(v) = reqwest::header::HeaderValue::from_str(&sid) {
        headers.insert(reqwest::header::HeaderName::from_static("session-id"), v);
    }

    headers.insert(
        reqwest::header::HeaderName::from_static(pinned_text::REQUEST_HEADER),
        sid.parse().unwrap(),
    );

    // spark 偶尔"只 reasoning 不出 message"（空响应）—— 最多重试一次。
    // 这里复用同一个 prompt_cache_key，避免同一入站请求被拆成两个服务端缓存上下文。
    let chat_resp;
    let mut token = token;
    // 401 静默刷新只允许发生一次，且只在 FollowCurrent 分支：
    // - SparkPro 是扫出来的号，不是 current，刷 current 等于刷错账号；
    // - HardRoute 是用户主动指定的，严格模式下 401 原样透回。
    let mut refresh_left =
        matches!(pick, ChatInboundPick::FollowCurrent | ChatInboundPick::PoolCurrent) as u32;
    // 空响应重试跟 401 刷新是两个独立预算。用同一个 `attempt` 计数会让"第二次
    // 尝试撞 401"消耗掉循环的最后一轮，然后带着 chat_resp=Null 掉出循环，把一个
    // 空的 200 当成成功回给客户端。上界仍然收敛：最多 1 次刷新 + 1 次空响应重试。
    let mut empty_retry_left = 1u32;
    // 429 切号预算，只给 FollowCurrent 分支。
    //
    // 这个函数原本对 429 什么都不做：`/v1/responses` 那条路径撞限额会
    // `mark_account_quota_depleted` + `pick_next_account` + `do_switch` 一路换到
    // 健康号，而 chat/completions 入站直接把 429 原样透回。Worker 任务 3022 就
    // 死在这里 —— 四张生活场景图都已通过验收，营销规划撞到 current 的 5h 限额，
    // 整个 attempt 被判为「营销构图方案未通过事实合同」，而池子里另外几个号是好的。
    //
    // 切的是 `store.current` 本身，不是"这一条请求偷偷换个号"：Worker 跟随
    // current，所以下一轮自然也走到新号上，这正是 401 分支注释里担心的
    // "下一轮又打到另一个账号上"的反面。SparkPro 是 glance 的通道，HardRoute 是
    // 用户明确指定的账号，两者都保持原样透回。
    let mut quota_switch_left = quota_switch_budget(pick);
    // 连续空响应切号：一条入站请求最多触发一次。
    let mut empty_switch_left = 1u32;
    loop {
        headers.insert("x-switcher-chat-account-id", account_id.parse().unwrap());
        let resp = match forward_chat_inbound_with_token(
            &state,
            &hyper::Method::POST,
            &format!("{}/responses", CHATGPT_ORIGIN),
            &headers,
            &body_bytes,
            &token,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                return error_response(StatusCode::BAD_GATEWAY, &format!("上游请求失败: {}", e))
            }
        };
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let body_started = std::time::Instant::now();
        let raw_bytes = match resp.bytes().await {
            Ok(raw) => {
                println!(
                    "[ChatInboundTransport] request_id={} phase=body_complete elapsed_ms={} bytes={}",
                    sid, body_started.elapsed().as_millis(), raw.len()
                );
                raw
            }
            Err(error) => {
                let message = format!("读取上游响应体失败: {}", error);
                eprintln!(
                    "[ChatInboundTransport] phase=body_error elapsed_ms={} detail={:?}",
                    body_started.elapsed().as_millis(), error.without_url()
                );
                return error_response(StatusCode::BAD_GATEWAY, &message);
            }
        };
        let upstream_body_bytes = raw_bytes.len();
        let raw = String::from_utf8_lossy(&raw_bytes).into_owned();
        if status.as_u16() == 401 && refresh_left > 0 {
            refresh_left -= 1;
            match silent_refresh_current(&state).await {
                SilentRefreshOutcome::Refreshed(fresh) => {
                    println!("[ChatInbound] current 401，静默刷新成功，用 current 重试");
                    token = fresh;
                    continue;
                }
                other => {
                    let why = match other {
                        SilentRefreshOutcome::LoggedOut => "current 已登出".to_string(),
                        SilentRefreshOutcome::NoRefreshToken => {
                            "current 没有 refresh_token".to_string()
                        }
                        SilentRefreshOutcome::OtherError(e) => e,
                        SilentRefreshOutcome::Refreshed(_) => unreachable!(),
                    };
                    // 刷不动就把上游 401 原样透回。这里刻意不切号 —— Worker 要的是
                    // "跟随 current"，悄悄换一个号会让下一轮又打到另一个账号上。
                    eprintln!("[ChatInbound] current 401 且刷新失败：{}", why);
                }
            }
        }
        if status.as_u16() == 429 && quota_switch_left > 0 {
            quota_switch_left -= 1;
            // 先把这个号冷却（真额度耗尽时再标 0），否则 pick_next_account 可能立刻又选中它。
            let info = parse_429_info(raw.as_bytes(), Some(&resp_headers));
            log_429_detail(
                "chat_inbound",
                "/backend-api/codex/responses",
                &name,
                raw.as_bytes(),
                Some(&resp_headers),
                &info,
            );
            mark_account_rate_limited(&state, &account_id, &info);
            match pick_next_account(&state) {
                PickResult::Found { id, token: next } => {
                    match do_switch(&state, &id, SwitchReason::Http429) {
                        Ok(()) => {
                            println!(
                                "[ChatInbound] current 429（{}），已切到账号 {} 并重试",
                                name, id
                            );
                            token = next;
                            account_id = id;
                            continue;
                        }
                        Err(e) => {
                            eprintln!("[ChatInbound] 429 切号失败：{}", e);
                        }
                    }
                }
                PickResult::Exhausted { earliest_reset } => {
                    eprintln!(
                        "[ChatInbound] current 429 且账号池已全部耗尽，最早恢复：{:?}",
                        earliest_reset
                    );
                }
            }
            // 切不动就落到下面把上游 429 原样透回。
        }
        if !status.is_success() {
            let msg = crate::chat_inbound::extract_upstream_error(&raw)
                .unwrap_or_else(|| format!("上游 HTTP {}", status.as_u16()));
            return error_response(
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                &msg,
            );
        }
        let parsed = crate::chat_inbound::responses_sse_to_chat(&raw, &model);
        // 有内容或有 tool_calls 就用它；否则（空响应）再试一次
        if chat_has_output(&parsed) {
            if let Ok(mut streaks) = empty_streaks().lock() {
                streaks.ok(&account_id);
            }
            clear_text_empty_response(&state.store, Some(&state.app_handle), &account_id);
            crate::model_integrity::observe(
                &state.store,
                Some(&state.app_handle),
                &account_id,
                &request_model(&body_bytes).unwrap_or_default(),
                resp_headers.contains_key(crate::model_integrity::MARKER),
            );
            chat_resp = parsed;
            break;
        }
        let retrying = empty_retry_left > 0;
        let has_upstream_error;
        let has_server_overloaded;
        {
            let errors = upstream_error_events(&raw, &token);
            let codes: Vec<String> = errors.iter().filter(|e| e["event"] == "error")
                .filter_map(|e| e["code"].as_str().map(str::to_string)).collect();
            has_upstream_error = !codes.is_empty();
            has_server_overloaded = errors.iter().any(|e| {
                let code = e["code"].as_str().unwrap_or("").to_lowercase();
                let msg = e["message"].as_str().unwrap_or("").to_lowercase();
                code == "server_is_overloaded"
                    || code == "server_overloaded"
                    || code == "model_at_capacity"
                    || code == "policy_capacity_unavailable"
                    || msg.contains("our servers are currently overloaded")
                    || msg.contains("selected model is at capacity")
                    || msg.contains("is at capacity")
            });
            if codes.is_empty() {
                crate::concurrency::record_error("upstream_empty_response", None);
            }
            for code in codes {
                crate::concurrency::record_error(&code, None);
            }
        }
        let actual_name = state.store.lock().ok()
            .and_then(|store| store.accounts.get(&account_id).map(|account| account.name.clone()));
        println!("[ChatInbound] {} {}",
            if has_server_overloaded {
                "流内 server_is_overloaded（按账号级 503 冷却并切号）"
            } else if retrying {
                "空响应，重试一次"
            } else {
                "空响应，重试后仍为空"
            },
            serde_json::json!({
                "request_id": sid, "account_id": account_id, "account": actual_name,
                "model": model, "upstream_status": status.as_u16(),
                "upstream_body_bytes": upstream_body_bytes,
                "upstream_body_preview": upstream_preview(&raw, &token),
                "upstream_events": upstream_event_summary(&raw),
                "upstream_errors": upstream_error_events(&raw, &token),
                "upstream_body_tail": upstream_tail(&raw, &token),
                "has_tools": has_tools, "has_images": image_count > 0,
                "image_count": image_count, "retrying": retrying,
            })
        );
        // 流内 server_is_overloaded / at capacity 属于上游瞬时算力拒绝：
        // 绝不冷却、不清 session_affinity、不切号（避免拆碎 prompt cache 并连带打挂其他健康号），
        // 仅同号短退避重试一次。
        if has_server_overloaded {
            if empty_retry_left > 0 {
                println!(
                    "[ChatInbound] {} 触发 server_is_overloaded/capacity：不切号不冷却，2s 后同号重试",
                    actual_name.as_deref().unwrap_or(&account_id)
                );
                empty_retry_left -= 1;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                continue;
            }
            println!(
                "[ChatInbound] {} 同号重试仍触发 server_is_overloaded/capacity：不切号，返回错误交由上游调用方退避",
                actual_name.as_deref().unwrap_or(&account_id)
            );
            return empty_chat_response(&sid);
        }
        if !retrying {
            if !has_upstream_error {
                if record_text_risk_signal(&state.store, Some(&state.app_handle), &account_id, RiskSignalKind::SilentEmpty) {
                    switch_away_from_risk_account(&state, &account_id);
                }
            }
            let follows_current =
                matches!(pick, ChatInboundPick::FollowCurrent | ChatInboundPick::PoolCurrent);
            let should_switch = follows_current
                && !has_upstream_error
                && empty_switch_left > 0
                && empty_streaks()
                    .lock()
                    .map(|mut s| s.empty(&account_id, Utc::now().timestamp()))
                    .unwrap_or(false);
            if should_switch {
                empty_switch_left -= 1;
                state.session_affinity.invalidate_account(&account_id);
                if let Ok(mut cd) = state.quota_cooldown.lock() {
                    cd.insert(account_id.clone(), Utc::now().timestamp() + EMPTY_COOLDOWN_SECS);
                }
                match pick_next_account(&state) {
                    PickResult::Found { id, token: next } if id != account_id => {
                        match do_switch(&state, &id, SwitchReason::EmptyResponses) {
                            Ok(()) => {
                                println!(
                                    "[ChatInbound] {} 连续 {} 次空响应，判定文本异常：冷却 {} 分钟，已切到账号 {} 并重试",
                                    actual_name.as_deref().unwrap_or(&account_id),
                                    EMPTY_SWITCH_THRESHOLD,
                                    EMPTY_COOLDOWN_SECS / 60,
                                    id
                                );
                                token = next;
                                account_id = id;
                                continue;
                            }
                            Err(e) => eprintln!("[ChatInbound] 空响应切号失败：{}", e),
                        }
                    }
                    _ => eprintln!(
                        "[ChatInbound] {} 连续空响应，但没有可切的健康号，保持不变",
                        account_id
                    ),
                }
            }
            return empty_chat_response(&sid);
        }
        empty_retry_left -= 1;
    }

    if want_stream {
        // stream=true：回 Chat Completions SSE，否则只认 SSE delta 的客户端（hermes）
        // 拿到普通 JSON 解析不出内容 → content=None → 空响应误判。
        let sse = crate::chat_inbound::chat_completion_to_sse(&chat_resp);
        Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .body(full_body(Bytes::from(sse)))
            .unwrap()
    } else {
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(full_body(Bytes::from(chat_resp.to_string())))
            .unwrap()
    }
}

/// 并发日志里的账号状态（名称、套餐、剩余额度）。
fn concurrency_account_meta(state: &ProxyState, id: Option<&str>) -> Option<crate::concurrency::AccountMeta> {
    let id = id?;
    let store = state.store.lock().ok()?;
    let account = store.accounts.get(id)?;
    let quota = account.cached_quota.as_ref();
    Some(crate::concurrency::AccountMeta {
        name: account.name.clone(),
        plan: quota.map(|q| q.plan_type.clone()),
        five_hour_left: quota.map(|q| q.five_hour_left),
        weekly_left: quota.map(|q| q.weekly_left),
    })
}

/// 账号 id → 显示名，给并发统计用。
fn account_display_names(state: &ProxyState) -> std::collections::HashMap<String, String> {
    state
        .store
        .lock()
        .map(|store| store.accounts.values().map(|a| (a.id.clone(), a.name.clone())).collect())
        .unwrap_or_default()
}

/// 并发统计外壳：记录来源、在途时长（含流式响应体）和错误状态，再交给真正的处理。
async fn handle_request(
    state: Arc<ProxyState>,
    req: Request<Incoming>,
    peer_addr: SocketAddr,
) -> Result<Response<ProxyBody>, Infallible> {
    if req.method() == Method::GET && req.uri().path() == "/stats/concurrency" {
        let body = crate::concurrency::snapshot(&account_display_names(&state));
        return Ok(Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(full_body(Bytes::from(body.to_string())))
            .unwrap());
    }
    let labels = state
        .store
        .lock()
        .map(|store| store.settings.concurrency_source_labels.clone())
        .unwrap_or_default();
    let tag = crate::concurrency::tag_for(peer_addr.ip(), req.headers(), &labels);
    // WS 升级在桥接任务里按轮次统计；GET（models、usage 之类）不算推理请求。
    if is_websocket_upgrade(&req) {
        let started = std::time::Instant::now();
        let result = crate::concurrency::with_request(tag.clone(), None, handle_request_inner(state, req, peer_addr)).await;
        let Ok(response) = result;
        let status = response.status();
        if status != StatusCode::SWITCHING_PROTOCOLS {
            crate::concurrency::with_request(tag, None, async {
                crate::concurrency::record_error(&format!("ws_reject_{}", status.as_u16()), None);
                crate::concurrency::log_note("ws_reject", serde_json::json!({
                    "status": status.as_u16(),
                    "dur_ms": started.elapsed().as_millis() as u64,
                }));
            })
            .await;
        }
        return Ok(response);
    }
    if req.method() != Method::POST {
        return crate::concurrency::with_request(tag, None, handle_request_inner(state, req, peer_addr)).await;
    }
    let path = req.uri().path().to_string();
    let guard = crate::concurrency::begin(crate::concurrency::Kind::Http, tag.clone(), &path);
    let id = guard.id();
    if path.contains("/images/") {
        crate::concurrency::annotate(id, Some("图片接口"), None, None);
    }
    let result = crate::concurrency::with_request(tag.clone(), Some(id), handle_request_inner(state, req, peer_addr)).await;
    let Ok(response) = result;
    let status = response.status();
    crate::concurrency::set_status(id, status.as_u16());
    for name in [
        "x-request-id",
        "x-oai-request-id",
        "openai-request-id",
        "cf-ray",
        "retry-after",
        "x-codex-primary-used-percent",
        "x-codex-secondary-used-percent",
        "x-switcher-account",
    ] {
        if let Some(value) = response.headers().get(name).and_then(|v| v.to_str().ok()) {
            crate::concurrency::set_upstream(id, name, value);
        }
    }
    if status.is_client_error() || status.is_server_error() {
        crate::concurrency::note_error(Some(id), &format!("http_{}", status.as_u16()), None);
    }
    // 守卫跟着响应体走：SSE 流结束（或客户端断开）时才算请求结束；顺便记首字节和流内错误。
    let (parts, body) = response.into_parts();
    let mut first_frame = true;
    let is_error_status = status.is_client_error() || status.is_server_error();
    let mut error_body_seen = false;
    let body = body
        .map_frame(move |frame| {
            let id = guard.id();
            if first_frame {
                first_frame = false;
                crate::concurrency::mark_first_byte(id);
            }
            if let Some(data) = frame.data_ref() {
                if is_error_status && !error_body_seen {
                    error_body_seen = true;
                    crate::concurrency::set_error_body(id, data);
                }
                crate::concurrency::sniff_sse(id, data);
            }
            frame
        })
        .boxed_unsync();
    Ok(Response::from_parts(parts, body))
}

async fn handle_request_inner(
    state: Arc<ProxyState>,
    req: Request<Incoming>,
    peer_addr: SocketAddr,
) -> Result<Response<ProxyBody>, Infallible> {
    state.stats.total_requests.fetch_add(1, Ordering::Relaxed);
    let pin=match pinned_text::parse_pin(req.headers(),peer_addr.ip(),req.method(),req.uri().path()) {
        Ok(pin)=>pin,
        Err((status,message))=>return Ok(error_response(status,&message)),
    };

    // ── 健康检查 ──
    if req.method() == Method::GET && req.uri().path() == "/health" {
        let total = state.stats.total_requests.load(Ordering::Relaxed);
        let switches = state.stats.auto_switches.load(Ordering::Relaxed);
        let body = serde_json::json!({
            "status": "ok",
            "total_requests": total,
            "auto_switches": switches,
            "switch_in_progress": state.switching.load(Ordering::SeqCst),
            "image_quota": state.image_limits.lock().ok().map(|limits| limits.snapshot(Utc::now().timestamp())),
            "pin_accounts": if peer_addr.ip().is_loopback() { pinned_text::accounts(&state) } else { Vec::new() },
        });
        return Ok(Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(full_body(Bytes::from(body.to_string())))
            .unwrap());
    }

    // 已连接 Google 账号时，将 Antigravity 模型合并进 Codex 原生模型目录。
    // Client 只需无密钥账号镜像即可展示；推理本机直出，ST 向 Mini 租用。
    if req.method() == Method::GET
        && (req.uri().path() == "/v1/models" || req.uri().path().ends_with("/models"))
    {
        if has_antigravity_account(&state) || has_named_relay_models(&state) {
            let headers = req.headers().clone();
            let path_and_query = req
                .uri()
                .path_and_query()
                .map(|value| value.as_str().to_string())
                .unwrap_or_else(|| "/v1/models".to_string());
            return Ok(handle_models_with_antigravity(state, &headers, &path_and_query).await);
        }
    }

    // ── WebSocket 升级检测 ──
    if is_websocket_upgrade(&req) {
        // DEBUG: dump 所有 upgrade headers，找 session_id 藏在哪
        {
            let dump_all = std::env::var("PROXY_DEBUG_ALL_HEADERS").is_ok();
            println!("[Proxy DEBUG] WS upgrade headers:");
            for (name, value) in req.headers() {
                let lower = name.as_str().to_lowercase();
                let v = if lower == "authorization" {
                    "(redacted)"
                } else {
                    value.to_str().unwrap_or("(non-ascii)")
                };
                // 默认只 print session 相关的，避免日志爆；设
                // PROXY_DEBUG_ALL_HEADERS=1 时打印真实客户端发的全部 header，
                // 用来核对官方 codex 的完整 header 集合。
                if dump_all
                    || lower.contains("session")
                    || lower.contains("codex")
                    || lower.contains("turn")
                    || lower.contains("originator")
                    || lower.contains("thread")
                    || lower.contains("conversation")
                    || lower.contains("trace")
                    || lower.contains("agent")
                {
                    println!("[Proxy DEBUG]   {}: {}", name, v);
                }
            }
        }
        // Desktop provides the selected model in a local routing hint. Route
        // provider models before opening any ChatGPT socket; the old late probe
        // added an avoidable handshake and could strand the first turn.
        if routing_hint_model(req.headers())
            .as_deref()
            .is_some_and(|model| {
                antigravity_model_available(&state, model)
                    || crate::relay_catalog::is_relay_model_slug(model)
            })
        {
            return handle_model_routed_websocket(state, req).await;
        }
        // Hard route 优先：WS upgrade body 是空的，只查 headers（codex 用
        // session_id / x-session-id / Session_id header 透 session_key 出来）。
        if let Some((_sk, account_id)) = resolve_hard_route(&state, &[], req.headers()) {
            if let Some(hard_relay) = relay_route_for_account(&state, &account_id) {
                if hard_relay.protocol == "chat_completions" {
                    println!(
                        "[Proxy] Hard route WS → chat_completions Relay 适配器（{}）",
                        hard_relay.account_id
                    );
                    return handle_chat_completions_relay_websocket(state, hard_relay, req).await;
                }
                // 绑定的 Relay 是 responses 协议 —— 当成普通 WS 直接进 handle_websocket，
                // 但需要把 store.current 临时改成绑定账号。WS 路径目前不支持 per-request
                // 账号覆盖，暂不实现该分支（用户应该选 chat_completions 协议的 Relay 才 ok）。
                println!(
                    "[Proxy] Hard route 绑定的 Relay 是 responses 协议，WS 路径暂不支持 per-request 覆盖，落回 current"
                );
            }
            // 绑定的不是 Relay（订阅号），WS 路径要做 per-request 账号覆盖很复杂。
            // 当前限制：hard route 在 WS 路径只对 chat_completions Relay 生效。
        }

        if let Some(relay) = current_relay_route(&state) {
            if relay.protocol == "chat_completions" {
                println!(
                    "[Proxy] WebSocket upgrade 转入 chat_completions Relay 适配器：{}",
                    req.uri()
                );
                return handle_chat_completions_relay_websocket(state, relay, req).await;
            }
            if relay.protocol == "responses" {
                // Most Responses relays expose HTTP/SSE only. Reuse the local
                // Responses bridge instead of assuming the relay also accepts
                // a native WebSocket handshake.
                println!(
                    "[Proxy] Responses Relay WS → local HTTP/SSE bridge: {}",
                    req.uri()
                );
                return handle_model_routed_websocket(state, req).await;
            }
        }
        println!("[Proxy] WebSocket upgrade 请求: {}", req.uri());
        return handle_websocket(state, req).await;
    }

    // ── 读取请求元数据 + body（client/server 分支共用）──
    let method = req.method().clone();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let mut req_headers = req.headers().clone();
    let previews_checked = req_headers.remove(PREVIEWS_CHECKED).is_some();
    let body_bytes = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => {
            eprintln!("[Proxy] 读取请求体失败: {}", e);
            return Ok(error_response(StatusCode::BAD_REQUEST, "读取请求体失败"));
        }
    };

    if let Some(account_id)=pin {
        return Ok(pinned_text::handle(&state,&method,&path_and_query,&req_headers,&body_bytes,&account_id).await);
    }

    // Images must bypass text affinity, preemptive switching, and generic 429 recovery.
    // Dispatch before JSON decoding so multipart edits remain byte-for-byte intact.
    if image_proxy::is_image_path(&path_and_query)
        && image_proxy::uses_chatgpt_pool(&state, &body_bytes, &req_headers)
    {
        return Ok(image_proxy::handle(&state, &method, &path_and_query, &req_headers, &body_bytes).await);
    }

    // ── 原生 Antigravity 模型路由 ──
    // Client 与 Codex 同构：Mini 只管 RT/ST，请求从当前运行 Codex 的机器直连 Google。
    let mut body_for_routing = match decode_request_body_for_routing(&req_headers, &body_bytes) {
        Ok(body) => body,
        Err(error) => return Ok(error_response(StatusCode::BAD_REQUEST, &error)),
    };
    let mut body_bytes = body_bytes;
    let path = path_and_query.split('?').next().unwrap_or_default();
    if !previews_checked && method == Method::POST
        && matches!(path, "/v1/responses" | "/responses" | "/v1/responses/compact" | "/responses/compact")
    {
        tool_previews::http(&mut req_headers, &mut body_for_routing, &mut body_bytes).await;
    }
    if let Some(model) = request_model(&body_for_routing) {
        if crate::relay_catalog::is_relay_model_slug(&model) {
            return Ok(handle_named_relay_response(
                state,
                method,
                &path_and_query,
                req_headers,
                body_for_routing,
                &model,
            )
            .await);
        }
        if antigravity_model_available(&state, &model) {
            return Ok(handle_antigravity_response(
                state,
                method,
                &path_and_query,
                body_for_routing,
            )
            .await);
        }
    }

    // ── OpenAI chat/completions 入站（glance 等 OpenAI 兼容客户端用 ChatGPT 账号的 codex 模型）──
    // 与下面 responses 路径完全独立：chat → 翻成 codex responses → 打 ChatGPT 上游 → 缓冲 SSE
    // → 组装回单条 chat/completions JSON。详见 chat_inbound 模块。
    {
        let p = path_and_query.split('?').next().unwrap_or("");
        if method == Method::POST && (p == "/v1/chat/completions" || p == "/chat/completions") {
            return Ok(handle_chat_inbound(state, &req_headers, &body_bytes).await);
        }
    }

    // ── Relay 路由前置处理 ──
    // 1) Hard route 优先覆盖 current；2) 当有效 Relay 存在时重写 body 里的
    // `model` 字段（codex 端发的 gpt-* → 上游实际模型）；3) Relay 不能走
    // client→Server 转发，必须在 token 解析前锁定它自己的 API key/base_url。
    let relay_route = current_relay_route(&state);
    let hard_route_relay: Option<RelayRoute> =
        resolve_hard_route(&state, &body_bytes, &req_headers)
            .and_then(|(_sk, aid)| relay_route_for_account(&state, &aid));
    let effective_relay = hard_route_relay.as_ref().or(relay_route.as_ref());
    let body_bytes = if let Some(r) = effective_relay {
        rewrite_model_in_body(
            &body_bytes,
            r.model_map.as_ref(),
            r.model_fallback.as_deref(),
        )
    } else {
        body_bytes
    };

    // ── chat_completions Relay 翻译分支 ──
    // Relay 上游只懂 /chat/completions（GLM Coding Plan / MiMo 等）→ 用 relay_translate 把
    // codex 的 /v1/responses 翻译成 chat 协议，调好上游再把响应（SSE 或 sync）反翻译回来。
    // 优先用 hard_route_relay（用户显式指定的路由）；否则用 current_relay_route。
    if let Some(r) = effective_relay {
        if r.protocol == "chat_completions" {
            return Ok(handle_chat_completions_relay(
                state.clone(),
                r.clone(),
                method.clone(),
                path_and_query.clone(),
                req_headers.clone(),
                body_bytes.clone(),
            )
            .await);
        }
    }

    // 所有 ChatGPT 账号均关闭「常规切号」时，在软件内直接拦截文本请求，不发往上游也不转发 Server。
    if effective_relay.is_none() {
        if let Some(resp) = text_pool_all_disabled_response(&state) {
            return Ok(resp);
        }
    }

    // 提取 session_key：用于 affinity 路由 + cache hit 记账（client 模式 affinity 由 Server 处理）
    let session_key = crate::session_affinity::extract_session_key(&body_bytes, &req_headers);

    // ── client 模式：先转发到 Server；Server 不可达或返回 402 deactivated 时回退本地 ──
    // 注意：Relay 账号不再走 Server。Relay 用 API key 直连上游，没有账号池/保活/401-切号
    // 那套需求，多一跳 LAN 纯加延迟。让 Relay 在 client 机器本地直接打上游
    // （chat_completions 协议已在更上游分支返回；responses 协议落到下面 get_upstream
    // 直发 unity2/packycode）。
    let (remote_mode, client_direct_upstream) = state
        .store
        .lock()
        .map(|s| {
            (
                s.settings.remote_mode.clone(),
                s.settings.client_direct_upstream,
            )
        })
        .unwrap_or((String::new(), false));

    // client_direct_upstream=true：HTTP 也走"本机直连上游"（跟 WS 同路）；
    // 只让 Server 管 RT/AT 轮换。跳过 forward_to_server 这一段，直接 fall through
    // 到下面的本地路径（resolve_token_with_affinity → forward_with_token）。
    // resolve_token_with_affinity 在 client 模式下会自动从 Server fetch_token，
    // 所以 token 中心化的语义保留。
    if remote_mode == "client" && effective_relay.is_none() && !client_direct_upstream {
        // 先尝试 silent retry：peek 响应首 chunk，撞 usage_limit_reached 就切号重试，最多 3 次
        match forward_to_server_with_silent_retry(
            &state,
            &method,
            &path_and_query,
            &req_headers,
            &body_bytes,
            3,
        )
        .await
        {
            Ok(Some(resp)) => return Ok(resp),
            Ok(None) => {
                // 402 deactivated：走老路径，重新 forward 一次拿 body 检查
                match forward_to_server_parts(
                    &state,
                    &method,
                    &path_and_query,
                    &req_headers,
                    &body_bytes,
                )
                .await
                {
                    Ok(mini_resp) => {
                        let resp_bytes = mini_resp.bytes().await.unwrap_or_default();
                        let lower = String::from_utf8_lossy(&resp_bytes).to_lowercase();
                        let is_deactivated = lower.contains("deactivated")
                            || lower.contains("account_deactivated")
                            || lower.contains("deactivated_workspace");
                        if is_deactivated {
                            println!("[Proxy] Server 返回 402 deactivated，尝试本地账号回退");
                            if let Some(resp) = try_local_fallback(
                                &state,
                                &method,
                                &path_and_query,
                                &req_headers,
                                &body_bytes,
                                session_key.as_deref(),
                            )
                            .await
                            {
                                return Ok(resp);
                            }
                        }
                        return Ok(Response::builder()
                            .status(402)
                            .header("content-type", "application/json")
                            .body(full_body(resp_bytes))
                            .unwrap_or_else(|_| {
                                error_response(StatusCode::PAYMENT_REQUIRED, "402")
                            }));
                    }
                    Err(e) => {
                        eprintln!("[Proxy] 402 二次取 body 失败: {}", e);
                        // 落到下面 fall-through
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "[Proxy] Server 转发失败（{}），fall through 到本地完整 401/429 处理路径",
                    e
                );
                // 不再 early-return：让执行流走到下面非 client 模式的完整逻辑去
                // （含 silent_refresh + try_switch_and_retry + SSE bootstrap）
                // 这样即使 Server 不可达，本机用 store.current 的 token 直连上游被 401 时，
                // 也会自动 refresh / 切号，而不是把 401 透回给 codex。
            }
        }
    }

    // 1. 获取认证信息：native Responses Relay 必须锁定 Relay 自己的 API key，
    // 不能让本地 HTTP/SSE bridge 回落到官方 OAuth token。chat_completions Relay
    // 已在上面的适配分支返回；其余请求才走账号池/affinity。
    // hard_routed=true 表示命中用户主动定义的 session_routes（严格模式：不要切号/refresh）。
    let (token, is_chatgpt, used_account_id, hard_routed) =
        if let Some(relay) = effective_relay.filter(|r| r.protocol == "responses") {
            let token = relay
                .api_key
                .clone()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "Responses Relay 缺少 API key".to_string());
            match token {
                Ok(token) => {
                    println!(
                        "[Proxy] native Responses Relay → {} {} (account={})",
                        method, path_and_query, relay.account_id
                    );
                    (
                        token,
                        false,
                        Some(relay.account_id.clone()),
                        hard_route_relay.is_some(),
                    )
                }
                Err(error) => return Ok(error_response(StatusCode::SERVICE_UNAVAILABLE, &error)),
            }
        } else {
            match resolve_token_with_affinity(&state, session_key.as_deref(),
                !request_is_spark_model(&body_bytes) && !current_has_luna_reserve_for_request(&state, &body_bytes)).await {
                Ok(t) => t,
                Err(e) => return Ok(error_response(StatusCode::SERVICE_UNAVAILABLE, &e)),
            }
        };
    let body_bytes = if is_chatgpt {
        normalize_chatgpt_responses_body(&body_bytes, &path_and_query, &req_headers)
    } else {
        body_bytes
    };
    let session_affinity_ctx = used_account_id.clone().map(|aid| AffinityCtx {
        affinity: state.session_affinity.clone(),
        session_key: session_key.clone(),
        account_id: aid,
        store: state.store.clone(),
        app_handle: Some(state.app_handle.clone()),
        proxy_state: Some(state.clone()),
    });
    let turn_state_cache_key = if is_chatgpt {
        replayable_worker_turn_state_key(&req_headers)
    } else {
        None
    };
    let turn_state_ctx = if is_chatgpt {
        used_account_id.clone().map(|account_id| TurnStateCtx {
            monitor: state.stats.turn_state.clone(),
            account_id,
            model: request_model(&body_bytes).unwrap_or_default(),
            session_key: session_key.clone(),
            cache_key: turn_state_cache_key.clone(),
            source: "http_response_header".to_string(),
        })
    } else {
        None
    };

    // 2. 根据认证模式路由上游（Relay 类型从 used_account_id 查 base_url）
    let relay_base_url = used_account_id
        .as_deref()
        .and_then(|id| account_relay_base_url(&state, id));
    let (upstream_url, upstream_host) =
        get_upstream(is_chatgpt, relay_base_url.as_deref(), &path_and_query);

    // 3. 透明 Header 转发（官方 responses-api-proxy 逻辑）
    if is_chatgpt && std::env::var("PROXY_DEBUG_ALL_HEADERS").is_ok() {
        println!(
            "[Proxy DEBUG] HTTP POST {} inbound headers:",
            path_and_query
        );
        for (name, value) in &req_headers {
            let lower = name.as_str().to_lowercase();
            let v = if lower == "authorization" {
                "(redacted)"
            } else {
                value.to_str().unwrap_or("(non-ascii)")
            };
            println!("[Proxy DEBUG]   {}: {}", name, v);
        }
    }
    let mut base_headers = build_upstream_headers(&req_headers, &upstream_host);
    if let Some(account_id) = used_account_id.as_deref() {
        inject_cached_turn_state(
            &mut base_headers,
            &state.stats.turn_state,
            turn_state_cache_key.as_deref(),
            account_id,
        );
    }

    // 5. 首次转发
    let upstream_resp = match forward_with_token(
        &state,
        &method,
        &upstream_url,
        &base_headers,
        &body_bytes,
        &token,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(error_response(
                StatusCode::BAD_GATEWAY,
                &format!("上游连接失败: {}", e),
            ))
        }
    };

    let status_code = upstream_resp.status();

    // 6. 封号检测（401/402/403）
    //    - 401/403 可能是 token 过期、登出、或封号；body 里有 deactivated 关键词视为封号
    //    - 402 Payment Required（deactivated_workspace）始终视为封号
    if status_code == reqwest::StatusCode::UNAUTHORIZED
        || status_code == reqwest::StatusCode::FORBIDDEN
        || status_code == reqwest::StatusCode::PAYMENT_REQUIRED
    {
        // 严格模式：硬路由命中时，401/402/403 一律原样透回，不切号、不 silent_refresh、
        // 也不标记账号。用户主动指定了这个号，他需要看到上游真实错误来决定是否重登/解禁。
        if hard_routed {
            let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
            println!(
                "[Proxy] Hard route 严格模式：上游 {} 原样透回，不触发切号",
                status_code
            );
            return Ok(Response::builder()
                .status(status_code.as_u16())
                .header("content-type", "application/json")
                .body(full_body(resp_bytes))
                .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "响应构建失败")));
        }
        // 记下触发错误的账号名（在 silent_refresh / 切号污染 store.current 之前）
        let triggering_account_name: String = state
            .store
            .lock()
            .ok()
            .and_then(|s| {
                let id = s.current.clone()?;
                s.accounts.get(&id).map(|a| a.name.clone())
            })
            .unwrap_or_else(|| "未知".to_string());

        let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
        let body_lower = String::from_utf8_lossy(&resp_bytes).to_lowercase();
        let body_hits_banned = body_lower.contains("deactivated")
            || body_lower.contains("banned")
            || body_lower.contains("suspended")
            || body_lower.contains("account_deactivated")
            || body_lower.contains("deactivated_workspace");
        let is_402 = status_code == reqwest::StatusCode::PAYMENT_REQUIRED;
        let banned = body_hits_banned || is_402;

        if banned {
            println!(
                "[Proxy] 封号检测触发（status={}），标记并切号...",
                status_code
            );
            mark_current_banned(&state);

            if let Some(resp) = try_switch_and_retry(
                &state,
                &method,
                &upstream_url,
                &base_headers,
                &body_bytes,
                session_key.as_deref(),
                SwitchReason::BannedDetected,
            )
            .await
            {
                return Ok(resp);
            }
        } else {
            // current 是 Relay 时跳过 silent_refresh —— Relay 账号用静态 API Key，
            // 没有 refresh_token 也不会被轮换/过期。401 几乎只可能是上游 hiccup 或
            // key 被用户手动 revoke。silent_refresh 跑下来必返 NoRefreshToken，
            // 旧逻辑会把账号永久标 is_token_invalid → UI 显示"过期" → 用户困惑。
            let current_is_relay = state
                .store
                .lock()
                .ok()
                .and_then(|s| {
                    let id = s.current.clone()?;
                    s.accounts.get(&id).map(|a| a.is_relay())
                })
                .unwrap_or(false);
            if current_is_relay {
                println!("[Proxy] 拦截到 401（Relay 账号），跳过 silent_refresh 直接试切号");
                if let Some(resp) = try_switch_and_retry(
                    &state,
                    &method,
                    &upstream_url,
                    &base_headers,
                    &body_bytes,
                    session_key.as_deref(),
                    SwitchReason::Http429,
                )
                .await
                {
                    return Ok(resp);
                }
                // 切号无果 → 把原 401 body 透回（用户能看到上游的真实错误信息）
                return Ok(Response::builder()
                    .status(status_code.as_u16())
                    .header("content-type", "application/json")
                    .body(full_body(resp_bytes))
                    .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "响应构建失败")));
            }
            // 非 Relay：401 可能是正常过期或被登出。
            // 按设计：client / solo 模式下 Server 是 RT 轮换的唯一权威，本机不独自 refresh
            // —— 优先问 Server 拿 fresh token，避免和 Server 撞轮换；Server 不可达再降级本地。
            // off / server 模式下本地直接 refresh。
            println!("[Proxy] 拦截到 401，尝试刷新 Token...");

            let outcome = silent_refresh_current(&state).await;
            match outcome {
                SilentRefreshOutcome::Refreshed(new_token) => {
                    if let Ok(retry_resp) = forward_with_token(
                        &state,
                        &method,
                        &upstream_url,
                        &base_headers,
                        &body_bytes,
                        &new_token,
                    )
                    .await
                    {
                        return Ok(build_stream_response(
                            retry_resp,
                            Some(state.tracker.clone()),
                            session_affinity_ctx.clone(),
                            turn_state_ctx.clone(),
                        ));
                    }
                }
                SilentRefreshOutcome::LoggedOut
                | SilentRefreshOutcome::OtherError(_)
                | SilentRefreshOutcome::NoRefreshToken => {
                    // 只有"明确的 auth 信号"才持久标记失效（铁律：网络层/容量/auth 抖动一律不标）：
                    //   LoggedOut      = OAuth 端点明确 invalid_grant / 登出 → is_logged_out
                    //   NoRefreshToken = 根本没 refresh_token，无法恢复     → is_token_invalid
                    //   OtherError     = 网络抖动 / 429 / 5xx / 连不上 auth.openai.com（Server 经
                    //                    192.168.2.250→38 出口，抖动是常态）→ 瞬时，绝不标记失效，
                    //                    只切号让本次请求走通，账号状态保持原样（否则好号被误判"过期"）
                    let mark_field: Option<&str> = match &outcome {
                        SilentRefreshOutcome::LoggedOut => Some("logged_out"),
                        SilentRefreshOutcome::NoRefreshToken => Some("token_invalid"),
                        SilentRefreshOutcome::OtherError(_) => None,
                        _ => unreachable!(),
                    };
                    let log_tag = match &outcome {
                        SilentRefreshOutcome::LoggedOut => "账号已登出/RT 被轮换".to_string(),
                        SilentRefreshOutcome::NoRefreshToken => {
                            "缺 refresh_token 无法刷新".to_string()
                        }
                        SilentRefreshOutcome::OtherError(e) => format!("瞬时刷新失败: {}", e),
                        _ => unreachable!(),
                    };
                    if let Some(field) = mark_field {
                        println!(
                            "[Proxy] silent_refresh 不可恢复（{}），标记 + 切号",
                            log_tag
                        );
                        if let Ok(mut store) = state.store.lock() {
                            if let Some(current_id) = store.current.clone() {
                                if let Some(acc) = store.accounts.get_mut(&current_id) {
                                    if field == "logged_out" {
                                        acc.is_logged_out = true;
                                    } else {
                                        acc.is_token_invalid = true;
                                    }
                                    let _ = store.save();
                                }
                            }
                        }
                    } else {
                        println!(
                            "[Proxy] silent_refresh 瞬时失败（{}），不标记失效，仅切号重试",
                            log_tag
                        );
                    }
                    if let Some(resp) = try_switch_and_retry(
                        &state,
                        &method,
                        &upstream_url,
                        &base_headers,
                        &body_bytes,
                        session_key.as_deref(),
                        SwitchReason::Http429,
                    )
                    .await
                    {
                        return Ok(resp);
                    }
                }
            }
        }

        // 所有切号尝试都失败 / 账号池耗尽。
        // **不要把上游原始 401 body 透回 codex**（典型文案：
        //   "Your access token could not be refreshed because you have since
        //    logged out or signed in to another account."），用户看了一头雾水、
        //   不知道是哪个号、也不知道是切号链失败还是 codex 自己出问题。
        // 改成清楚的中文+英文错误，包含触发账号名，方便对照排查。
        let friendly = serde_json::json!({
            "error": {
                "type": "invalid_request_error",
                "code": "all_accounts_exhausted",
                "message": format!(
                    "[Codex Switcher] 触发账号「{}」失效或限额，自动切号链已经试过所有可用号都失败 / 已耗尽。请打开 Codex Switcher 检查账号面板：刷新配额、重新登录失效的号、或者手动切到健康的订阅号。原上游响应已存日志。 / Triggering account \"{}\" failed; auto-switch chain exhausted all candidates.",
                    triggering_account_name, triggering_account_name
                ),
                "param": null,
            }
        });
        let body_bytes = serde_json::to_vec(&friendly).unwrap_or(resp_bytes.to_vec());
        eprintln!(
            "[Proxy] 401/403 链路完全失败，原始上游 body 前 200 字符: {}",
            String::from_utf8_lossy(&resp_bytes)
                .chars()
                .take(200)
                .collect::<String>()
        );
        let _ = state.app_handle.emit(
            "proxy-account-failed",
            &format!(
                "账号「{}」401/限额耗尽，切号链失败",
                triggering_account_name
            ),
        );
        return Ok(Response::builder()
            .status(status_code.as_u16())
            .header("content-type", "application/json")
            .body(full_body(Bytes::from(body_bytes)))
            .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "响应构建失败")));
    }

    // 7. HTTP 429：按 body 内容分流
    //   - body 含 server_is_overloaded / slow_down → **全局过载**，同号 backoff retry
    //     （切号撞同样错，烧账号没用）
    //   - body 含 usage_limit_reached / insufficient_quota / usage_not_included
    //     → per-account 配额耗尽，切号
    //   - 其他 429（无明确 code） → 默认切号
    //
    // `/responses/compact` 特殊处理：
    // 验证 codex 源码（codex-rs/codex-api/src/common.rs CompactionInput）后确认，
    // compact 请求体 **不带 response_id**，body 是 `input: Vec<ResponseItem>`（完整
    // 对话历史）+ 标准参数；headers 也明确传 `turn_state=None`。所以切到新号重试在
    // 协议层是合法的 —— 之前 0.5.14 关闭切号是基于"response_id 绑死账号"的错误假设。
    //
    // 这里改成：先乐观切号重试。
    //   - 重试拿到 2xx → 真无损切号，codex 不感知错误
    //   - 重试拿到 4xx（仍有别的服务端绑定如 session_id / 信任度问题）→ **不把 4xx 透回**
    //     codex（4xx 是 terminal，整条对话就死了），改成把原始 429 透回（transient，codex
    //     只是放弃这次 compact，session 继续工作）
    let is_compact_path = path_and_query.contains("/responses/compact");
    if status_code == reqwest::StatusCode::TOO_MANY_REQUESTS && is_compact_path {
        let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
        crate::concurrency::note_upstream_reject("compact", 429, &resp_bytes);
        if hard_routed {
            println!("[Proxy] Hard route 严格模式：compact 429 原样透回");
            return Ok(Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .body(full_body(resp_bytes))
                .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "429")));
        }
        println!("[Proxy] compact 路径 429，尝试切号重试（最多 5 个号）...");
        mark_current_quota_depleted(&state);
        const COMPACT_MAX_SWITCH_ATTEMPTS: usize = 5;
        for attempt in 0..COMPACT_MAX_SWITCH_ATTEMPTS {
            let Some(retry_resp) = dispatch_quota_switch_retry(
                &state,
                &method,
                &upstream_url,
                &base_headers,
                &body_bytes,
                session_key.as_deref(),
                SwitchReason::Http429,
            )
            .await
            else {
                println!(
                    "[Proxy] compact 第 {}/{} 次切号无候选可选，停止",
                    attempt + 1,
                    COMPACT_MAX_SWITCH_ATTEMPTS
                );
                break;
            };

            let retry_status = retry_resp.status();
            if retry_status.is_success() {
                println!(
                    "[Proxy] compact 切号重试成功（{}），第 {} 次无损切号",
                    retry_status,
                    attempt + 1
                );
                return Ok(retry_resp);
            }

            // 把 4xx body 缓出来留作 log + 判断要不要再切
            let retry_headers = retry_resp.headers().clone();
            let retry_body = match retry_resp.into_body().collect().await {
                Ok(c) => c.to_bytes(),
                Err(e) => {
                    eprintln!("[Proxy] compact 重试 body 读取失败: {}", e);
                    Bytes::new()
                }
            };
            let preview: String = String::from_utf8_lossy(&retry_body)
                .chars()
                .take(400)
                .collect();
            println!(
                "[Proxy] compact 第 {} 次切号返 {} body[0:400]={:?}",
                attempt + 1,
                retry_status,
                preview
            );

            // 4xx 类账号特异性失败（plan 不够、session 绑定等）→ 当前账号也标耗尽，
            // 让 dispatch_quota_switch_retry 下一轮请求 Server 换不同的号
            if retry_status.is_client_error() {
                mark_current_quota_depleted(&state);
                if attempt + 1 < COMPACT_MAX_SWITCH_ATTEMPTS {
                    println!(
                        "[Proxy] compact 4xx 视为该号不可用，继续试下一个号 ({}/{})",
                        attempt + 2,
                        COMPACT_MAX_SWITCH_ATTEMPTS
                    );
                    continue;
                }
                // 全部用完仍 4xx → 伪装 429 给 codex（避免 4xx 触发 codex 终端崩）
                println!(
                    "[Proxy] compact 试完 {} 个号仍 4xx，伪装 429 透回（最后一次 status={}）",
                    COMPACT_MAX_SWITCH_ATTEMPTS, retry_status
                );
                break;
            }

            // 5xx 类（服务端临时） → 也透回 4xx body 让 codex 自己决定（已经能透回非 4xx）
            println!(
                "[Proxy] compact 切号后返 {} 5xx 类，透回原响应",
                retry_status
            );
            let mut builder = Response::builder().status(retry_status);
            for (k, v) in retry_headers.iter() {
                if is_private_upstream_response_header(k.as_str()) {
                    continue;
                }
                builder = builder.header(k, v);
            }
            return Ok(builder
                .body(full_body(retry_body))
                .unwrap_or_else(|_| error_response(retry_status, "5xx")));
        }
        return Ok(Response::builder()
            .status(429)
            .header("content-type", "application/json")
            .body(full_body(resp_bytes))
            .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "429")));
    }
    if status_code == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let resp_429_headers = upstream_resp.headers().clone();
        let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
        crate::concurrency::note_upstream_reject("http", 429, &resp_bytes);
        if hard_routed {
            println!("[Proxy] Hard route 严格模式：429 原样透回");
            return Ok(Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .body(full_body(resp_bytes))
                .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "429")));
        }
        // Spark 模型 429 = Pro 专属子限额耗尽，与基础额度无关：**不切号、不标耗尽**，
        // 原样把 429 透回给 Spark 调用方（glance/hermes）。否则会把当前账号误判成没额度
        // 切走，连带把同账号上正常的 gpt-5.5 会话踢到没额度的号 → 任务停。
        if request_is_spark_model(&body_bytes) {
            println!("[Proxy] Spark 模型 429（Pro 子限额耗尽），不切号，原样透回 429");
            return Ok(Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .body(full_body(resp_bytes))
                .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "429")));
        }
        if current_has_luna_reserve_for_request(&state, &body_bytes) {
            println!("[Proxy] Luna Reserve 可用，429 不切号，仅关闭本次请求");
            return Ok(Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .body(full_body(resp_bytes))
                .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "429")));
        }
        let body_lower = String::from_utf8_lossy(&resp_bytes).to_lowercase();
        let is_capacity = body_lower.contains("server_is_overloaded")
            || body_lower.contains("slow_down")
            || matches_global_capacity(&body_lower);

        if is_capacity {
            println!("[Proxy] HTTP 429 + body 含 capacity 关键词，同号 backoff retry...");
            // 同号 backoff retry 3 次（复用与 step 7.5 同样的逻辑思路）
            for attempt in 1..=3u64 {
                let backoff = std::time::Duration::from_secs(2 * attempt);
                tokio::time::sleep(backoff).await;
                let (retry_token, _) =
                    match resolve_token_with_affinity(&state, session_key.as_deref(),
                !request_is_spark_model(&body_bytes) && !current_has_luna_reserve_for_request(&state, &body_bytes)).await {
                        Ok((t, c, _, _)) => (t, c),
                        Err(_) => continue,
                    };
                if let Ok(retry_resp) = forward_with_token(
                    &state,
                    &method,
                    &upstream_url,
                    &base_headers,
                    &body_bytes,
                    &retry_token,
                )
                .await
                {
                    let s = retry_resp.status();
                    if s == reqwest::StatusCode::OK {
                        println!("[Proxy] 429 capacity 同号 retry 第 {} 次成功", attempt);
                        crate::concurrency::note_current("proxy_retry", &format!("429_capacity_same_account_ok_attempt_{}", attempt));
                        if is_sse_response(&retry_resp) {
                            let h = retry_resp.headers().clone();
                            let stream = retry_resp.bytes_stream().boxed();
                            let resp = build_streaming_response_with_bootstrap(
                                state.clone(),
                                s,
                                h,
                                stream,
                                method.clone(),
                                upstream_url.clone(),
                                base_headers.clone(),
                                body_bytes.clone(),
                                session_affinity_ctx.clone(),
                                turn_state_ctx.clone(),
                            );
                            return Ok(resp);
                        }
                        return Ok(build_stream_response(
                            retry_resp,
                            Some(state.tracker.clone()),
                            session_affinity_ctx.clone(),
                            turn_state_ctx.clone(),
                        ));
                    }
                    if s == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || (s.as_u16() >= 500 && s.as_u16() < 600)
                    {
                        continue;
                    }
                    return Ok(build_stream_response(
                        retry_resp,
                        Some(state.tracker.clone()),
                        session_affinity_ctx.clone(),
                        turn_state_ctx.clone(),
                    ));
                }
            }
            println!("[Proxy] 429 capacity 同号 retry 三次都失败，降级走切号兜底");
            crate::concurrency::note_current("proxy_retry", "429_capacity_same_account_failed_3_then_switch");
            // 撑不住 → 切号兜底
        }

        // 走切号路径（per-account 限额 OR capacity 同号 retry 失败兜底）
        let limited_id = used_account_id.clone().or_else(|| {
            state.store.lock().ok().and_then(|s| s.current.clone())
        });
        if is_capacity {
            if let Some(account_id) = limited_id.as_deref() {
                mark_account_quota_depleted(&state, account_id);
            }
        } else {
            let info = parse_429_info(&resp_bytes, Some(&resp_429_headers));
            let label = limited_id
                .as_deref()
                .map(|id| account_label(&state, id))
                .unwrap_or_default();
            let path = upstream_url
                .split('?')
                .next()
                .unwrap_or("")
                .trim_start_matches(CHATGPT_ORIGIN);
            log_429_detail("http", path, &label, &resp_bytes, Some(&resp_429_headers), &info);
            println!("[Proxy] HTTP 429 (per-account 限额)，按 429 类型冷却并切号...");
            crate::concurrency::note_current("proxy_switch", "429_per_account_switch");
            if let Some(account_id) = limited_id.as_deref() {
                mark_account_rate_limited(&state, account_id, &info);
            }
        }
        if let Some(resp) = dispatch_quota_switch_retry(
            &state,
            &method,
            &upstream_url,
            &base_headers,
            &body_bytes,
            session_key.as_deref(),
            SwitchReason::Http429,
        )
        .await
        {
            return Ok(resp);
        }
        // 切号失败/账号耗尽 → 缓冲原始 429 返回
        return Ok(Response::builder()
            .status(429)
            .header("content-type", "application/json")
            .body(full_body(resp_bytes))
            .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "429")));
    }

    // 7.5 上游容量满 → 同号 backoff retry，不切号
    // 典型场景：OpenAI 模型池过载，返回 5xx + body "Selected model is at capacity..."
    // 或 HTTP 200 + JSON body 含 server_overloaded / at capacity（codex App 内部 API
    // 调用偶尔会用这种）。两种都不是单号问题，切号也撞同样错；同号等几秒重试就能继续。
    let is_json_response = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase().contains("json"))
        .unwrap_or(false);
    let should_check_capacity_body = (status_code.as_u16() >= 500 && status_code.as_u16() < 600)
        || (status_code == reqwest::StatusCode::OK && is_json_response);
    if should_check_capacity_body {
        let (resp_headers, resp_bytes) = match buffer_upstream_response(upstream_resp).await {
            Ok(parts) => parts,
            Err(response) => return Ok(response),
        };
        let body_lower = String::from_utf8_lossy(&resp_bytes).to_lowercase();
        let is_capacity = matches_global_capacity(&body_lower)
            || status_code == reqwest::StatusCode::SERVICE_UNAVAILABLE
            || body_lower.contains("server_is_overloaded")
            || body_lower.contains("slow_down");
        if is_capacity {
            crate::concurrency::note_upstream_reject("capacity", status_code.as_u16(), &resp_bytes);
            println!(
                "[Proxy] 上游 {} + 容量满，同号 backoff retry...",
                status_code
            );
            for attempt in 1..=3u64 {
                let backoff = std::time::Duration::from_secs(2 * attempt);
                tokio::time::sleep(backoff).await;
                let (retry_token, _) =
                    match resolve_token_with_affinity(&state, session_key.as_deref(),
                !request_is_spark_model(&body_bytes) && !current_has_luna_reserve_for_request(&state, &body_bytes)).await {
                        Ok((t, c, _, _)) => (t, c),
                        Err(_) => continue,
                    };
                if let Ok(retry_resp) = forward_with_token(
                    &state,
                    &method,
                    &upstream_url,
                    &base_headers,
                    &body_bytes,
                    &retry_token,
                )
                .await
                {
                    let s = retry_resp.status();
                    if s == reqwest::StatusCode::OK {
                        println!("[Proxy] 容量满同号 retry 第 {} 次成功", attempt);
                        crate::concurrency::note_current("proxy_retry", &format!("5xx_capacity_same_account_ok_attempt_{}", attempt));
                        // 200 + SSE 走 bootstrap，否则透传
                        if is_sse_response(&retry_resp) {
                            let h = retry_resp.headers().clone();
                            let stream = retry_resp.bytes_stream().boxed();
                            let resp = build_streaming_response_with_bootstrap(
                                state.clone(),
                                s,
                                h,
                                stream,
                                method.clone(),
                                upstream_url.clone(),
                                base_headers.clone(),
                                body_bytes.clone(),
                                session_affinity_ctx.clone(),
                                turn_state_ctx.clone(),
                            );
                            return Ok(resp);
                        }
                        return Ok(build_stream_response(
                            retry_resp,
                            Some(state.tracker.clone()),
                            session_affinity_ctx.clone(),
                            turn_state_ctx.clone(),
                        ));
                    }
                    if s.as_u16() >= 500 && s.as_u16() < 600 {
                        // 还是 5xx，下一轮 backoff
                        continue;
                    }
                    // 其他 status：当作正常响应退出 retry 透传
                    return Ok(build_stream_response(
                        retry_resp,
                        Some(state.tracker.clone()),
                        session_affinity_ctx.clone(),
                        turn_state_ctx.clone(),
                    ));
                }
            }
            println!("[Proxy] 容量满同号 retry 三次都失败，降级走切号兜底");
            crate::concurrency::note_current("proxy_retry", "5xx_capacity_same_account_failed_3_then_switch");
            // 撑不住 → 当 quota 路径处理（切号），最后兜底也失败再返 502
            if let Some(resp) = dispatch_quota_switch_retry(
                &state,
                &method,
                &upstream_url,
                &base_headers,
                &body_bytes,
                session_key.as_deref(),
                SwitchReason::Http429,
            )
            .await
            {
                return Ok(resp);
            }
            // 全部失败 → 把缓冲下来的原始 5xx body 转一个 generic 502，**不带原文**
            return Ok(error_response(
                StatusCode::BAD_GATEWAY,
                "上游容量满且重试无果",
            ));
        }
        // 不是容量满的 5xx → 缓冲下来的 body 透传给 codex
        return Ok(response_builder_with_upstream_headers(status_code, &resp_headers)
            .body(full_body(resp_bytes))
            .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "5xx 透传")));
    }

    // 7.6 其他 4xx（400/404/422 等）：上游通常返 {"detail":"Bad Request"} 一类的 FastAPI
    // 错误体。proxy 不切号、不重试，但把 path + body 前 1KB 写 log，方便排错。
    if status_code.is_client_error()
        && status_code != reqwest::StatusCode::UNAUTHORIZED
        && status_code != reqwest::StatusCode::FORBIDDEN
        && status_code != reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        let resp_bytes = upstream_resp.bytes().await.unwrap_or_default();
        let preview: String = String::from_utf8_lossy(&resp_bytes)
            .chars()
            .take(1024)
            .collect();
        println!(
            "[Proxy] 上游 {} {} body: {}",
            status_code.as_u16(),
            upstream_url,
            preview
        );
        return Ok(Response::builder()
            .status(status_code.as_u16())
            .header("content-type", "application/json")
            .body(full_body(resp_bytes))
            .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "4xx 透传失败")));
    }

    // 8. 成功响应（200 + SSE）→ 立刻返回 Response，body 流内部跑 bootstrap+心跳+切号
    if status_code == reqwest::StatusCode::OK && is_sse_response(&upstream_resp) {
        let resp_status = upstream_resp.status();
        let resp_headers = upstream_resp.headers().clone();
        let raw_stream = upstream_resp.bytes_stream().boxed();

        let resp = build_streaming_response_with_bootstrap(
            state.clone(),
            resp_status,
            resp_headers,
            raw_stream,
            method.clone(),
            upstream_url.clone(),
            base_headers.clone(),
            body_bytes.clone(),
            session_affinity_ctx.clone(),
            turn_state_ctx.clone(),
        );
        // 后台检查预防性切号（保持原行为）
        let state_clone = state.clone();
        tokio::spawn(async move {
            if should_preemptive_switch(&state_clone)
                && !current_has_luna_reserve_for_request(&state_clone, &body_bytes)
            {
                if let Some(_switch_guard) = SwitchGuard::try_acquire(&state_clone.switching)
                {
                    if let PickResult::Found { id, .. } = pick_next_account(&state_clone) {
                        let _ = do_switch(&state_clone, &id, SwitchReason::QuotaThreshold);
                    }
                }
            }
        });
        return Ok(resp);
    }

    // 9. 非 SSE / 其它 status → 旧的透传路径
    let resp = build_stream_response(
        upstream_resp,
        Some(state.tracker.clone()),
        session_affinity_ctx,
        turn_state_ctx,
    );

    // 后台检查预防性切号
    let state_clone = state.clone();
    tokio::spawn(async move {
        if should_preemptive_switch(&state_clone)
            && !current_has_luna_reserve_for_request(&state_clone, &body_bytes)
        {
            if let Some(_switch_guard) = SwitchGuard::try_acquire(&state_clone.switching)
            {
                if let PickResult::Found { id, .. } = pick_next_account(&state_clone) {
                    let _ = do_switch(&state_clone, &id, SwitchReason::QuotaThreshold);
                }
            }
        }
    });

    Ok(resp)
}

async fn request_remote_quota_switch(
    base: &str,
    secret: &str,
    from: Option<&str>,
    reason: &str,
) -> Result<crate::remote_client::RemoteSwitchOutcome, String> {
    tokio::time::timeout(
        REMOTE_SWITCH_TIMEOUT,
        crate::remote_client::request_switch(base, secret, from, reason),
    )
    .await
    .map_err(|_| "remote quota switch timed out".to_string())?
}

/// client 模式：让 Server 仲裁切号，然后用新 token 重试
async fn try_remote_switch_and_retry(
    state: &ProxyState,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    session_key: Option<&str>,
    reason_label: &str,
) -> Option<Response<ProxyBody>> {
    let (mut current_id, primary, fallback, secret) = {
        let store = state.store.lock().ok()?;
        (
            store.current.clone(),
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
            store.settings.remote_shared_secret.clone(),
        )
    };
    if secret.is_empty() {
        eprintln!("[Proxy] client 模式但未配置 remote_shared_secret");
        return None;
    }
    let base = match crate::remote_client::resolve_base_url(&primary, &fallback).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[Proxy] 解析 Server 地址失败: {}", e);
            return None;
        }
    };

    for attempt in 0..MAX_429_RETRIES {
        let outcome = match request_remote_quota_switch(
            &base,
            &secret,
            current_id.as_deref(),
            reason_label,
        )
        .await
        {
            Ok(o) => o,
            Err(e) => {
                eprintln!("[Proxy] 向 Server 请求切号失败: {}", e);
                return None;
            }
        };
        if outcome.exhausted {
            eprintln!("[Proxy] Server 告知无可用账号，停止重试");
            return None;
        }
        let Some(new_current) = outcome.current.clone() else {
            return None;
        };
        // 把 Server 的 current 同步到本机（拉 token + 写 auth.json）
        if let Err(e) = adopt_remote_current(state, &base, &secret, &new_current).await {
            eprintln!("[Proxy] 采纳 Server current 失败: {}", e);
            return None;
        }
        current_id = Some(new_current.clone());
        let (new_token, _) = match get_current_token(state).await {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[Proxy] 获取新 token 失败: {}", e);
                return None;
            }
        };
        // 切号到新账号 → prompt_cache_key 拼 account_id + 剥 x-codex-turn-state
        let body_for_new = rewrite_prompt_cache_key(body, &new_current);
        let headers_no_ts = headers_without_turn_state(base_headers);
        match forward_and_bootstrap(
            state,
            method,
            upstream_url,
            &headers_no_ts,
            &body_for_new,
            &new_token,
            session_key,
        )
        .await
        {
            BootstrappedForward::Ok(resp) => {
                state.stats.auto_switches.fetch_add(1, Ordering::Relaxed);
                let _ = state
                    .app_handle
                    .emit("proxy-account-switched", &outcome.name.unwrap_or_default());
                return Some(resp);
            }
            BootstrappedForward::RateLimit | BootstrappedForward::Capacity => {
                println!(
                    "[Proxy] 第 {} 次 Server 切号后仍限额/容量满，再试",
                    attempt + 1
                );
                continue;
            }
            BootstrappedForward::Unauthorized => {
                // Server 给的 token 失效（罕见，Server 应该已经 refresh 过了）。继续 retry，
                // 下一轮 request_switch 会让 Server 选别的号
                println!("[Proxy] 第 {} 次 Server 切号 token 失效，再试", attempt + 1);
                continue;
            }
            BootstrappedForward::Banned => {
                println!(
                    "[Proxy] 第 {} 次 Server 切号目标号疑似封号，再试",
                    attempt + 1
                );
                // Server 那侧的封号判定由 Server 自己处理；本机继续向 Server 询问
                continue;
            }
            BootstrappedForward::Failed(e) => {
                eprintln!("[Proxy] 重试请求失败: {}", e);
                return None;
            }
        }
    }
    None
}

/// 把 Server 的 current 采纳到本机 store：拉 token、写 auth.json、更新 store.current
fn remote_auto_switch_allowed(store: &AccountStore, id: &str) -> bool {
    store.accounts.get(id).is_some_and(|account| {
        store.settings.allow_auto_switch_to_free
            || !account.cached_quota.as_ref().is_some_and(|quota| {
                matches!(quota.plan_type.trim().to_ascii_lowercase().as_str(), "free" | "unknown")
            })
    })
}

async fn adopt_remote_current(
    state: &ProxyState,
    base: &str,
    secret: &str,
    new_id: &str,
) -> Result<(), String> {
    let t = crate::remote_client::fetch_token(base, secret, new_id).await?;
    // 先检查账号是否存在（短作用域 lock）
    let had_account = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        store.accounts.contains_key(new_id)
    };
    if !had_account {
        // Server 上有但本机没有 → 拉整个账号列表同步
        if let Ok(list) = crate::remote_client::list_accounts(base, secret).await {
            if let Ok(mut s) = state.store.lock() {
                for a in list {
                    s.accounts.insert(a.id.clone(), a);
                }
                let _ = s.save();
            }
        }
    }
    // 写入新 token + 更新 current（短作用域 lock，无 await）
    // 注意：anchor 设置时**只更新 store.current**，不动 disk auth.json，
    // 保住手机 bridge 走的 anchor 镜像。proxy 路由走 store.current 的 token，跟 disk 解耦。
    let auth_to_write = {
        let mut store = state.store.lock().map_err(|e| e.to_string())?;
        // Server CAS replies may return its existing Free current, bypassing
        // candidate scoring. Apply this client's policy before adopting it.
        if !remote_auto_switch_allowed(&store, new_id) {
            return Err("Remote account is excluded by local auto-switch policy".into());
        }
        store.sync_account_from_auth_json(new_id, t.auth_json.clone());
        let auth = store
            .accounts
            .get(new_id)
            .map(|acc| acc.to_codex_auth_value());
        store.current = Some(new_id.to_string());
        let _ = store.save();
        auth
    };
    if let Some(auth) = auth_to_write {
        // anchor-guarded：跳过 anchor 不匹配的写盘
        write_codex_auth_respecting_anchor(state, new_id, &auth);
    }
    if let Some(token) = AccountStore::extract_access_token(&t.auth_json) {
        remote_token_cache_put(new_id, &token, token.starts_with("eyJ"));
    }
    // 同 do_switch 的理由：client 模式被 Server 推过来的切号也不该牵连无关 bridge。
    // 真正"该断的"那条 bridge 在 limit 检测里自己会送 Close。
    let _ = state.app_handle.emit("accounts-updated", ());
    Ok(())
}

/// 切号并重试（最多 MAX_429_RETRIES 次）
async fn try_switch_and_retry(
    state: &ProxyState,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    session_key: Option<&str>,
    reason: SwitchReason,
) -> Option<Response<ProxyBody>> {
    // Pre-flight：记录入口时的 current，以便最后兜底恢复
    let entry_current = state.store.lock().ok().and_then(|s| s.current.clone());

    // current 是 Relay 时按设置决定 401/429 是否自动切走
    {
        let store = state.store.lock().ok();
        let cur_is_relay = store
            .as_ref()
            .and_then(|s| s.current.clone())
            .and_then(|id| {
                store
                    .as_ref()
                    .unwrap()
                    .accounts
                    .get(&id)
                    .map(|a| a.is_relay())
            })
            .unwrap_or(false);
        let allow_out = store
            .map(|s| s.settings.relay_auto_switch_out)
            .unwrap_or(true);
        if cur_is_relay && !allow_out {
            println!(
                "[Proxy] current 是 Relay 且 relay_auto_switch_out=false，不自动切（{:?}）",
                reason
            );
            return None;
        }
    }
    for attempt in 0..MAX_429_RETRIES {
        match pick_next_account(state) {
            PickResult::Found { id, token } => {
                if let Err(e) = do_switch(state, &id, reason.clone()) {
                    eprintln!("[Proxy] 切号失败: {}", e);
                    continue;
                }
                // 切号到新账号 → prompt_cache_key 拼 account_id + 剥 x-codex-turn-state
                let body_for_new = rewrite_prompt_cache_key(body, &id);
                let headers_no_ts = headers_without_turn_state(base_headers);
                match forward_and_bootstrap(
                    state,
                    method,
                    upstream_url,
                    &headers_no_ts,
                    &body_for_new,
                    &token,
                    session_key,
                )
                .await
                {
                    BootstrappedForward::Ok(resp) => {
                        println!("[Proxy] 第 {} 次切号重试成功", attempt + 1);
                        return Some(resp);
                    }
                    BootstrappedForward::RateLimit => {
                        println!("[Proxy] 第 {} 次切号后仍限额（status/流内）", attempt + 1);
                        mark_current_quota_depleted(state);
                        continue;
                    }
                    BootstrappedForward::Capacity => {
                        println!(
                            "[Proxy] 第 {} 次切号目标号也容量满（全局过载），再试下一个",
                            attempt + 1
                        );
                        // 容量满不是该号的问题，不要 mark_quota_depleted；直接换下一个看运气
                        continue;
                    }
                    BootstrappedForward::Banned => {
                        println!("[Proxy] 第 {} 次切号目标号疑似封号", attempt + 1);
                        mark_current_banned(state);
                        continue;
                    }
                    BootstrappedForward::Unauthorized => {
                        // 切到的号 401：多半只是 access_token 过期（rt 还活着）——pick_next
                        // 给的是 store 里的旧 access_token，切号前没刷新。先静默刷新这个号
                        // （do_switch 后它已是 store.current）再重试一次；只有 OAuth 端点给出
                        // 明确登出 / invalid_grant 才标记，网络 / 瞬时 / 跨 IP 吊销一律不标，
                        // 避免把 rt 健康的好号误判成"过期"（团队/免费号被切号风暴扫射误伤）。
                        match silent_refresh_current(state).await {
                            SilentRefreshOutcome::Refreshed(fresh) => {
                                match forward_and_bootstrap(
                                    state,
                                    method,
                                    upstream_url,
                                    &headers_no_ts,
                                    &body_for_new,
                                    &fresh,
                                    session_key,
                                )
                                .await
                                {
                                    BootstrappedForward::Ok(resp) => {
                                        println!(
                                            "[Proxy] 第 {} 次切号目标号刷新后成功",
                                            attempt + 1
                                        );
                                        return Some(resp);
                                    }
                                    _ => {
                                        // 刷新出新 token 仍 401 = 瞬时/跨 IP 吊销，本轮跳过不标记
                                        println!(
                                            "[Proxy] 第 {} 次切号目标号刷新后仍 401（瞬时），跳过不标记",
                                            attempt + 1
                                        );
                                        continue;
                                    }
                                }
                            }
                            SilentRefreshOutcome::LoggedOut => {
                                println!(
                                    "[Proxy] 第 {} 次切号目标号已登出/RT 轮换，标记 is_logged_out",
                                    attempt + 1
                                );
                                if let Ok(mut store) = state.store.lock() {
                                    if let Some(acc) = store.accounts.get_mut(&id) {
                                        acc.is_logged_out = true;
                                        let _ = store.save();
                                    }
                                }
                                continue;
                            }
                            SilentRefreshOutcome::NoRefreshToken => {
                                println!(
                                    "[Proxy] 第 {} 次切号目标号缺 refresh_token，标记 is_token_invalid",
                                    attempt + 1
                                );
                                if let Ok(mut store) = state.store.lock() {
                                    if let Some(acc) = store.accounts.get_mut(&id) {
                                        acc.is_token_invalid = true;
                                        let _ = store.save();
                                    }
                                }
                                continue;
                            }
                            SilentRefreshOutcome::OtherError(e) => {
                                println!(
                                    "[Proxy] 第 {} 次切号目标号刷新瞬时失败（{}），跳过不标记",
                                    attempt + 1,
                                    e
                                );
                                continue;
                            }
                        }
                    }
                    BootstrappedForward::Failed(e) => {
                        eprintln!("[Proxy] 切号后转发失败: {}", e);
                        continue;
                    }
                }
            }
            PickResult::Exhausted { earliest_reset } => {
                let msg = if let Some(ts) = earliest_reset {
                    let dt = chrono::DateTime::from_timestamp(ts, 0)
                        .map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_else(|| "未知".to_string());
                    format!("所有账号额度已耗尽，最早恢复：{}", dt)
                } else {
                    "所有账号额度已耗尽".to_string()
                };
                eprintln!("[Proxy] {}", msg);
                let _ = state.app_handle.emit("proxy-all-exhausted", &msg);
                restore_current_if_flagged(state, entry_current.as_deref());
                return None;
            }
        }
    }
    restore_current_if_flagged(state, entry_current.as_deref());
    None
}

/// `try_switch_and_retry` 的 retry 循环里每次 attempt 都会先 `do_switch` 改
/// `store.current`，所以失败收尾时 store.current 通常停在最后一个被试过的（已被
/// 标记为 banned / token_invalid / logged_out 的）坏账号上。下次 proxy 收到请求
/// 会用这个坏号 → 又 401/429 → 又走 try_switch_and_retry → 死循环。
///
/// 这里收尾：如果 `store.current` 是已标记的坏号，尝试把 current 改回入口时的
/// `entry_id`（如果它还健康），否则随便找一个健康账号顶上。**不发任何请求**，
/// 纯本地 store 矫正。
fn restore_current_if_flagged(state: &ProxyState, entry_id: Option<&str>) {
    let mut store = match state.store.lock() {
        Ok(s) => s,
        Err(_) => return,
    };
    let current_id = match store.current.clone() {
        Some(id) => id,
        None => return,
    };
    let current_flagged = store
        .accounts
        .get(&current_id)
        .map(|a| a.is_banned || a.is_token_invalid || a.is_logged_out)
        .unwrap_or(false);
    if !current_flagged {
        return; // current 健康，不动
    }

    // 先看 entry 那个号还能不能用
    let entry_ok = entry_id
        .filter(|eid| *eid != current_id.as_str())
        .and_then(|eid| store.accounts.get(eid))
        .map(|a| !a.is_banned && !a.is_token_invalid && !a.is_logged_out)
        .unwrap_or(false);
    // 兜底候选：遵守 `relay_auto_switch_in` 约束 —— 默认 false 时不能挑 Relay
    // 类账号（否则用户手切到订阅号、自动切链失败后会被收尾切到 GLM/MiMo 这种
    // 中转，违反"非订阅号只能手动切"的预期）。
    let allow_relay = store.settings.relay_auto_switch_in;
    let revert_to: Option<String> = if entry_ok {
        entry_id.map(String::from)
    } else {
        store
            .accounts
            .iter()
            .find(|(id, a)| {
                id.as_str() != current_id.as_str()
                    && !a.is_banned
                    && !a.is_token_invalid
                    && !a.is_logged_out
                    && (allow_relay || !a.is_relay())
            })
            .map(|(id, _)| id.clone())
    };
    if let Some(target_id) = revert_to {
        let target_name = store
            .accounts
            .get(&target_id)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        println!(
            "[Proxy] 切号链失败收尾：current 是坏号 {}, 矫正回 {}",
            current_id, target_id
        );
        if let Err(e) = store.switch_to(&target_id, true) {
            eprintln!("[Proxy] 收尾矫正 switch_to 失败: {}", e);
        } else {
            let _ = store.save();
            invalidate_remote_token_cache();
            let _ = state
                .app_handle
                .emit("proxy-account-switched", &target_name);
            let _ = state.app_handle.emit("accounts-updated", ());
        }
    } else {
        eprintln!("[Proxy] 切号链失败收尾：无健康账号可恢复，current 仍指向坏号");
    }
}

// ────────────────────────────────────────────────────────────────
// HTTP 转发与响应构建
// ────────────────────────────────────────────────────────────────

/// 把 Server 的 remote-api URL（端口通常是 18081）换成 proxy URL（默认 18080）
fn derive_server_proxy_url(api_url: &str, proxy_port: u16) -> Option<String> {
    let u = reqwest::Url::parse(api_url.trim()).ok()?;
    let host = u.host_str()?;
    Some(format!("{}://{}:{}", u.scheme(), host, proxy_port))
}

/// 切号到新账号时调用：复制 headers + 剥掉 `x-codex-turn-state`。
/// 这个 header 是 OpenAI 服务端给的 sticky-routing token，绑定到颁发它的账号/分片。
/// 老账号的 turn-state 在新账号上无效甚至有害（可能 401 或路由错误）。
/// codex-rs 自己的 client.rs:360-370 注释也明说"must not send between different turns"。
/// 切号 = 跨 turn，必须剥。
fn headers_without_turn_state(base: &reqwest::header::HeaderMap) -> reqwest::header::HeaderMap {
    let mut h = base.clone();
    h.remove("x-codex-turn-state");
    h.remove("x-client-request-id");
    h.remove("idempotency-key");
    h.remove("x-request-id");
    h
}

/// 找到本次 bearer token 对应的 ChatGPT workspace account id。
///
/// 优先检查 current，兼容普通切号；再按 token 精确查找，兼容 session affinity / hard route
/// 在不修改 current 的情况下临时使用其它账号。只有 ChatGPT OAuth 账号才返回 account id，
/// OpenAI API key / Relay 必须移除客户端遗留的 `chatgpt-account-id`。
fn account_store_id_for_token(state: &ProxyState, token: &str) -> Option<String> {
    let store = state.store.lock().ok()?;
    account_id_for_token_in_store(&store, token)
}

fn account_id_for_token_in_store(store: &AccountStore, token: &str) -> Option<String> {
    store
        .accounts
        .values()
        .find(|account| {
            AccountStore::extract_access_token(&account.auth_json).as_deref() == Some(token)
        })
        .map(|account| account.id.clone())
}

/// Account whose exit node and device identity a request must use. Falls back to the JWT
/// identity: a token rotated in the store mid-request no longer matches by value, and an
/// unresolved account would be sent from the default IP.
fn egress_account_id_for_token(state: &ProxyState, token: &str) -> Option<String> {
    let store = state.store.lock().ok()?;
    egress_account_id_in_store(&store, token)
}

fn egress_account_id_in_store(store: &AccountStore, token: &str) -> Option<String> {
    account_id_for_token_in_store(store, token).or_else(|| {
        let email = crate::proxy_nodes::email_from_jwt(token)?;
        let mut same_email: Vec<_> = store
            .accounts
            .values()
            .filter(|a| {
                a.is_chatgpt_oauth()
                    && crate::proxy_nodes::normalize_email_key(&a.name).as_deref() == Some(&email)
            })
            .collect();
        // Every account of one email shares a node; prefer a bound one, then a stable order.
        same_email.sort_by_key(|a| (a.proxy_node.is_none(), a.id.clone()));
        same_email.first().map(|a| a.id.clone())
    })
}

fn chatgpt_account_id_for_token(state: &ProxyState, token: &str) -> Option<String> {
    let store = state.store.lock().ok()?;

    let matches_token = |account: &crate::account::Account| {
        account.is_chatgpt_oauth()
            && AccountStore::extract_access_token(&account.auth_json).as_deref() == Some(token)
    };

    if let Some(current) = store
        .current
        .as_deref()
        .and_then(|id| store.accounts.get(id))
    {
        if matches_token(current) {
            return AccountStore::extract_account_id(&current.auth_json);
        }
    }

    store
        .accounts
        .values()
        .find(|account| matches_token(account))
        .and_then(|account| AccountStore::extract_account_id(&account.auth_json))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ClientIdentity {
    email_key: Option<String>,
    installation_id: Option<String>,
    os: Option<String>,
    terminal: Option<String>,
    version: Option<String>,
    fallback_ua: Option<String>,
}

fn client_identity(_state: &ProxyState) -> ClientIdentity {
    crate::client_identity::current()
        .map(|i| ClientIdentity {
            email_key: None,
            installation_id: i.installation_id,
            os: i.os,
            terminal: None,
            version: i.version,
            fallback_ua: None,
        })
        .unwrap_or_default()
}

/// 按邮箱派生稳定、独立的 UUID 格式 session_id/thread_id：
/// 同一个会话留在同一个邮箱时永远保持相同的 UUID（不破坏粘性路由与缓存），
/// 一旦切到另一个邮箱，立刻变成完全无关的 UUID，杜绝跨号通过 session-id/thread-id 关联。
fn derive_email_session_id(email_key: &str, raw_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"codex-switcher:email-session-id:v1:");
    hasher.update(email_key.trim().to_ascii_lowercase().as_bytes());
    hasher.update(b":");
    hasher.update(raw_id.trim().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

/// 按邮箱派生稳定、独立的 UUID 格式 installation_id：
/// - 同一邮箱在 3090 / 本机 / Mini Mac 上永远得到同一个 installation_id（共享 Server base_id + 归一化邮箱）；
/// - 不同邮箱彼此完全隔离，避免多号共享同一设备 ID 暴露号池特征。
fn derive_email_installation_id(base_id: &str, email_key: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"codex-switcher:email-installation-id:v1:");
    hasher.update(base_id.trim().as_bytes());
    hasher.update(b":");
    hasher.update(email_key.trim().to_ascii_lowercase().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn client_identity_for_account(state: &ProxyState, account_id: Option<&str>) -> ClientIdentity {
    let mut identity = client_identity(state);
    let email_key = account_id.and_then(|aid| {
        state.store.lock().ok().and_then(|store| {
            store
                .accounts
                .get(aid)
                .and_then(|acc| crate::proxy_nodes::normalize_email_key(&acc.name))
        })
    });
    if let Some(email) = email_key {
        let base_id = identity
            .installation_id
            .as_deref()
            .unwrap_or("codex-switcher-default");
        identity.email_key = Some(email.clone());
        identity.installation_id = Some(derive_email_installation_id(base_id, &email));
        let (os, term) = crate::codex_ua::device_profile_for_email(&email);
        identity.os = Some(os.to_string());
        identity.terminal = Some(term.to_string());
        identity.fallback_ua = Some(crate::codex_ua::codex_user_agent_for_email(&email));
    }
    identity
}

/// 把出站请求头里的设备指纹按账号/邮箱统一，并剥掉遥测里的本机路径与 git commit hash：
/// `x-codex-installation-id`、`x-codex-turn-metadata`（改 `installation_id`、删 `workspaces`）、User-Agent 的系统段。
fn unify_client_identity_headers(headers: &mut reqwest::header::HeaderMap, identity: &ClientIdentity) {
    use reqwest::header::{HeaderValue, USER_AGENT};
    if let Some(id) = identity.installation_id.as_deref() {
        if headers.contains_key("x-codex-installation-id") {
            if let Ok(v) = HeaderValue::from_str(id) {
                headers.insert("x-codex-installation-id", v);
            }
        }
    }
    if let Some(email) = identity.email_key.as_deref() {
        for hdr_name in ["session-id", "thread-id", "x-session-id"] {
            if let Some(orig) = headers
                .get(hdr_name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            {
                let derived = derive_email_session_id(email, &orig);
                if let Ok(v) = HeaderValue::from_str(&derived) {
                    headers.insert(hdr_name, v);
                }
            }
        }
    }
    let meta = headers
        .get("x-codex-turn-metadata")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok());
    if let Some(mut meta) = meta {
        let mut changed = false;
        if let Some(id) = identity.installation_id.as_deref() {
            if meta.get("installation_id").and_then(|v| v.as_str()).is_some_and(|v| v != id) {
                meta["installation_id"] = serde_json::Value::String(id.to_string());
                changed = true;
            }
        }
        if let Some(email) = identity.email_key.as_deref() {
            if let Some(orig_sid) = meta
                .get("session_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
            {
                let derived = derive_email_session_id(email, &orig_sid);
                if orig_sid != derived {
                    meta["session_id"] = serde_json::Value::String(derived);
                    changed = true;
                }
            }
        }
        if let Some(obj) = meta.as_object_mut() {
            if obj.remove("workspaces").is_some() {
                changed = true;
            }
        }
        if changed {
            if let Ok(v) = HeaderValue::from_str(&meta.to_string()) {
                headers.insert("x-codex-turn-metadata", v);
            }
        }
    }
    let Some(original) = headers.get(USER_AGENT).and_then(|v| v.to_str().ok()).map(str::to_string) else {
        if let Some(fallback) = identity.fallback_ua.as_deref() {
            if let Ok(v) = HeaderValue::from_str(fallback) {
                headers.insert(USER_AGENT, v);
            }
        }
        return;
    };
    let mut ua = original.clone();
    // If caller sent a generic Python/Node/curl SDK User-Agent (no OS parens, e.g. 3090 image script),
    // replace with this email's dedicated Codex CLI User-Agent so all accounts don't share one SDK UA.
    if !ua.contains('(') {
        if let Some(fallback) = identity.fallback_ua.as_deref() {
            ua = fallback.to_string();
        }
    } else {
        if let Some(os) = identity.os.as_deref() {
            ua = rewrite_user_agent_os(&ua, os).unwrap_or(ua);
        }
        if let Some(term) = identity.terminal.as_deref() {
            ua = rewrite_user_agent_terminal(&ua, term).unwrap_or(ua);
        }
        if let Some(version) = identity.version.as_deref() {
            ua = rewrite_user_agent_version(&ua, version).unwrap_or(ua);
        }
    }
    if ua != original {
        if let Ok(v) = HeaderValue::from_str(&ua) {
            headers.insert(USER_AGENT, v);
        }
    }
}

/// Replace the terminal token right after the first `(...)` in a `codex_*` User-Agent.
fn rewrite_user_agent_terminal(ua: &str, terminal: &str) -> Option<String> {
    let (product, _) = ua.split_once('/')?;
    if !product.starts_with("codex_") {
        return None;
    }
    let open = ua.find('(')?;
    let close = open + ua[open..].find(')')?;
    let after = ua[close + 1..].trim_start();
    if after.is_empty() {
        return Some(format!("{} {}", &ua[..=close], terminal));
    }
    let mut parts = after.splitn(2, char::is_whitespace);
    let current_term = parts.next()?;
    let rest = parts.next().unwrap_or("");
    if current_term == terminal {
        return None;
    }
    if rest.is_empty() {
        Some(format!("{} {}", &ua[..=close], terminal))
    } else {
        Some(format!("{} {} {}", &ua[..=close], terminal, rest))
    }
}

/// `codex_exec/0.160.0 (…) unknown (codex_exec; 0.160.0)` → 两处版本号都换成 `version`。
/// 只改 codex CLI 系（codex_exec / codex_cli_rs 等），桌面端的版本体系不同，不动。
fn rewrite_user_agent_version(ua: &str, version: &str) -> Option<String> {
    let (product, rest) = ua.split_once('/')?;
    if !product.starts_with("codex_") {
        return None;
    }
    let original = rest.split(|c: char| c.is_whitespace()).next()?;
    (!original.is_empty() && original != version).then(|| ua.replace(original, version))
}

/// `codex_exec/0.160.0 (Ubuntu 22.04; x86_64) …` → 把第一个括号里的系统段换成 `os`。
fn rewrite_user_agent_os(ua: &str, os: &str) -> Option<String> {
    let open = ua.find('(')?;
    let close = open + ua[open..].find(')')?;
    (ua[open + 1..close] != *os).then(|| format!("{}({}){}", &ua[..open], os, &ua[close + 1..]))
}

/// 请求体（HTTP body / WS response.create 帧）里 `client_metadata["x-codex-installation-id"]`
/// 的原值换成设定值。只做字符串替换，不重排 JSON。
fn unify_client_identity_body(text: &str, identity: &ClientIdentity) -> Option<String> {
    let id = identity.installation_id.as_deref()?;
    if !text.contains("x-codex-installation-id") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let original = value
        .get("client_metadata")
        .and_then(|m| m.get("x-codex-installation-id"))
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty() && *v != id)?;
    Some(text.replace(original, id))
}

fn unify_ws_frame(msg: tungstenite::Message, identity: &ClientIdentity) -> tungstenite::Message {
    if let tungstenite::Message::Text(ref text) = msg {
        if let Some(rewritten) = unify_client_identity_body(text, identity) {
            return tungstenite::Message::Text(rewritten.into());
        }
    }
    msg
}

/// 最终出站前原子绑定 bearer token 与其 ChatGPT workspace account id。
/// 先删除任何客户端/桌面壳传入的旧 account id，再按本次实际选择的 token 重建。
fn bind_reqwest_upstream_identity(
    headers: &mut reqwest::header::HeaderMap,
    token: &str,
    chatgpt_account_id: Option<&str>,
) {
    headers.remove(reqwest::header::AUTHORIZATION);
    headers.remove(CHATGPT_ACCOUNT_ID_HEADER);

    if let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token)) {
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    if let Some(account_id) = chatgpt_account_id {
        if let Ok(value) = reqwest::header::HeaderValue::from_str(account_id) {
            headers.insert(
                reqwest::header::HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
                value,
            );
        }
    }
}

fn bind_websocket_upstream_identity(
    headers: &mut tungstenite::http::HeaderMap,
    token: &str,
    chatgpt_account_id: Option<&str>,
) {
    headers.remove(hyper::header::AUTHORIZATION);
    headers.remove(CHATGPT_ACCOUNT_ID_HEADER);

    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", token)) {
        headers.insert(hyper::header::AUTHORIZATION, value);
    }
    if let Some(account_id) = chatgpt_account_id {
        if let Ok(value) = HeaderValue::from_str(account_id) {
            headers.insert(HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER), value);
        }
    }
}

/// 构造上游请求的透明转发 header（剔除 host/authorization/connection，注入上游 Host）
fn build_upstream_headers(
    req_headers: &hyper::HeaderMap,
    upstream_host: &str,
) -> reqwest::header::HeaderMap {
    let mut h = reqwest::header::HeaderMap::new();
    for (name, value) in req_headers {
        let lower = name.as_str().to_ascii_lowercase();
        if lower == "authorization"
            || lower == pinned_text::PIN_HEADER
            || lower == pinned_text::REQUEST_HEADER
            || lower == CHATGPT_ACCOUNT_ID_HEADER
            || lower == "host"
            || lower == "connection"
            || lower == "content-length"
            || lower == "transfer-encoding"
            || lower == "trailer"
            || lower == "accept-encoding"
            || lower == "cookie"
        {
            continue;
        }
        // `session_id`（下划线）不是官方 codex 客户端会发的 header —— 真实客户端
        // 用的是 `session-id`/`thread-id`（连字符）。它只被 resolve_hard_route
        // 当作本地路由 key 使用，一旦透传给 chatgpt.com 就变成"同一账号上反复出现
        // 的固定非标准 header"，是比随机值更显眼的自动化流量指纹。本地路由用完
        // 就该在这里剥掉，不让它离开这台机器。
        // `x-worker-id`/`x-task-id`：pod-worker 自己的任务追踪 header，同样
        // 从不是官方客户端会发的字段，只对本地/日志有意义，不该离开这台机器。
        // `x-pod-worker-route`：本地硬路由专用 key（见 resolve_hard_route），
        // 同理只对本地有意义。
        // `x-pi-agent-sdk`：只用于入站 body 兼容归一化，不能成为上游身份指纹。
        // `x-pod-worker-follow-current`：chat 入站的本地选号标记（见
        // WORKER_FOLLOW_CURRENT_HEADER）。chat 入站自己从零构造出站 header，本来
        // 就漏不出去；在这里一并剥掉是为了让"不外泄"成为被强制的性质而不是巧合。
        // 对 Codex 是空操作 —— responses/WS 路径上没有任何客户端会发这个 header。
        if lower == "session_id"
            || lower == "x-worker-id"
            || lower == "x-task-id"
            || lower == WORKER_ROUTE_HEADER
            || lower == WORKER_FOLLOW_CURRENT_HEADER
            || lower == "x-pi-agent-sdk"
            || lower == "traceparent"
            || lower == "tracestate"
            || lower == "baggage"
            || lower == "x-forwarded-for"
            || lower == "x-real-ip"
            || lower == "forwarded"
            || lower == "via"
            || lower.starts_with("x-stainless-")
        {
            continue;
        }
        if let Ok(rn) = reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()) {
            if let Ok(rv) = reqwest::header::HeaderValue::from_bytes(value.as_bytes()) {
                h.append(rn, rv);
            }
        }
    }
    if let Ok(host_val) = reqwest::header::HeaderValue::from_str(upstream_host) {
        h.insert(reqwest::header::HOST, host_val);
    }
    // 本代理使用无自动解压的 reqwest client，且需要对响应体做 SSE 嗅探 / JSON 解析。
    // 统一声明 identity，避免上游返回 gzip/br 导致客户端或代理侧解包失败（如 Codex 0.177.1 刷 /v1/models 失败）。
    h.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    h
}

/// chat_completions Relay 专用 header 构造：只透传 Accept / User-Agent 等无害的，
/// 不带 codex 私有 header（x-codex-*、session_id、thread_id、OpenAI-Beta、
/// traceparent 等）。
///
/// 历史背景：在 GLM Coding Plan 边缘 WAF 上观测到，只要带 codex 那堆 `x-codex-*`
/// header POST `/api/coding/paas/v4/chat/completions`，请求就会被路由到一个
/// 不接 POST 的 handler，返回 `405 METHOD_NOT_ALLOWED`。curl 同样的 URL + body
/// 但不带 codex header，照样 200。chat_completions 协议本身只需要 Auth + JSON。
fn build_chat_relay_upstream_headers(upstream_host: &str) -> reqwest::header::HeaderMap {
    let mut h = reqwest::header::HeaderMap::new();
    h.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
    );
    h.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static("codex-switcher-relay/1.0"),
    );
    if let Ok(host_val) = reqwest::header::HeaderValue::from_str(upstream_host) {
        h.insert(reqwest::header::HOST, host_val);
    }
    // 本代理使用无自动解压的 reqwest client，且需要对响应体做 SSE 嗅探 / JSON 解析。
    // 统一声明 identity，避免上游返回 gzip/br 导致客户端或代理侧解包失败（如 Codex 0.177.1 刷 /v1/models 失败）。
    h.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    h
}

/// client 模式专用：把已解析好的请求部件原样透传到 Server 的 proxy 端口。
/// 返回原始 reqwest::Response，由调用方决定是流式透传还是（针对 402 等）缓冲后重试。
async fn forward_to_server_parts(
    state: &ProxyState,
    method: &hyper::Method,
    path_and_query: &str,
    req_headers: &hyper::HeaderMap,
    body: &Bytes,
) -> Result<reqwest::Response, String> {
    let (primary, fallback, proxy_port) = {
        let s = state.store.lock().map_err(|e| e.to_string())?;
        (
            s.settings.remote_server_url.clone(),
            s.settings.remote_server_url_fallback.clone(),
            s.settings.proxy_port,
        )
    };

    let api_base = crate::remote_client::resolve_forward_base_url(&primary, &fallback)
        .await
        .map_err(|e| format!("Server 不可达: {}", e))?;
    let proxy_base = derive_server_proxy_url(&api_base, proxy_port)
        .ok_or_else(|| format!("无法从 {} 构造 Server proxy URL", api_base))?;
    let upstream_url = format!("{}{}", proxy_base, path_and_query);
    println!("[Proxy] → server forward: {} {}", method, upstream_url);

    let mut fwd_headers = reqwest::header::HeaderMap::new();
    for (name, value) in req_headers {
        let lower = name.as_str().to_ascii_lowercase();
        if lower == "host"
            || lower == "authorization"
            || lower == CHATGPT_ACCOUNT_ID_HEADER
            || lower == "connection"
        {
            continue;
        }
        if let Ok(rn) = reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()) {
            if let Ok(rv) = reqwest::header::HeaderValue::from_bytes(value.as_bytes()) {
                fwd_headers.append(rn, rv);
            }
        }
    }

    let reqwest_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::POST);
    // Server 永远是 LAN/ZeroTier 私有 IP，必须绕开系统代理（防 Clash 截走）。
    // state.client 是共享 client、走系统代理用于打 ChatGPT/Relay 上游，这里另起一个。
    let no_proxy_client = server_forward_client()?;
    no_proxy_client
        .request(reqwest_method, &upstream_url)
        .headers(fwd_headers)
        .body(body.to_vec())
        .send()
        .await
        .map_err(|e| format!("转发到 Server 失败: {e:?}"))
}

fn server_forward_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        // SSE has no total duration limit. Each successful read resets the idle timer.
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(180))
        .build()
        .map_err(|e| format!("构建 no_proxy client 失败: {}", e))
}

/// 写 `~/.codex/auth.json` 但**尊重手机锚约束**：anchor 设置了且 account_id != anchor
/// 时跳过写盘并 log，避免把 anchor 的 disk 镜像覆盖掉、手机 bridge 鉴权挂。
///
/// 适用于"被动"写盘路径：silent_refresh、adopt_remote_current、proxy 拿 Server token
/// 后回写本机这类 background 操作。手动切号（lib.rs::switch_account）走的是"主动"路径，
/// 用户明知道在切，那条继续无视 anchor、覆盖 disk。
fn write_codex_auth_respecting_anchor(
    state: &ProxyState,
    account_id: &str,
    auth: &serde_json::Value,
) {
    let blocked = state
        .store
        .lock()
        .map(|s| !s.should_write_disk_for(account_id))
        .unwrap_or(false);
    if blocked {
        println!(
            "[Proxy] 手机锚生效，跳过写 ~/.codex/auth.json（{} != anchor）",
            account_id
        );
        return;
    }
    if let Err(e) = crate::account::AccountStore::write_codex_auth_extended_expiry(auth) {
        eprintln!("[Proxy] 写 ~/.codex/auth.json 失败: {}", e);
    }
}

/// 在 client mode 把 forward_to_server_parts 的响应 peek 一下首 chunk，看是否撞限额；
/// 撞了就调 Server /switch + retry，最多 `max_retries` 次。
///
/// **核心目的**：实现"无损切号" —— 让 codex 看不到 usage_limit_reached 错误。
/// 之前 client mode HTTP 路径裸透传响应（`build_stream_response(mini_resp, None, None)`），
/// chatgpt.com 返的 usage_limit error 直接传到 codex Desktop UI，用户看到 "已切号但还是错"
/// 的错觉 —— 实际上 WS 路径异步切了号，但这条 HTTP 请求已经把 error body 透回去了。
///
/// 返回值：
/// - `Ok(Some(resp))`：要返给 codex 的响应（成功或最后一次重试失败都走这里）
/// - `Ok(None)`：402 Deactivated，让外层走 try_local_fallback 老路径
/// - `Err(e)`：forward_to_server 本身报错（Server 不可达），让外层 fall-through 到本地直连
async fn forward_to_server_with_silent_retry(
    state: &ProxyState,
    method: &hyper::Method,
    path_and_query: &str,
    req_headers: &hyper::HeaderMap,
    body: &Bytes,
    max_retries: u32,
) -> Result<Option<Response<ProxyBody>>, String> {
    // peek 限额检测复用 PER_ACCOUNT_LIMIT_KEYWORDS：除了 *_reached / *_exceeded 等
    // wire code，还含人类可读文案 "usage limit" / "hit your usage limit" / "too many
    // requests" —— Team/组织管理员设的用量上限文案
    // ("You've hit your usage limit. ... send a request to your admin ...") 的 code
    // 不一定是 usage_limit_reached，必须靠 message 文本兜底，否则不切号。
    //
    // Spark 请求例外：Spark 是 Pro 专属子限额，跟基础额度是两个池子。它的 429 不该触发
    // 切号（Server 端 handle_request 也对 spark 429 原样透回），这里把 max_retries 归零，
    // 只 forward 一次、不调 /switch，直接把 429 透回 Spark 调用方。
    let max_retries = if request_is_spark_model(body) {
        0
    } else {
        max_retries
    };
    for attempt in 0..=max_retries {
        let mini_resp =
            match forward_to_server_parts(state, method, path_and_query, req_headers, body).await {
                Ok(r) => r,
                Err(e) => return Err(e),
            };
        let status = mini_resp.status();
        let headers = mini_resp.headers().clone();

        // 402 deactivated 走外层老路径处理 try_local_fallback
        if status == reqwest::StatusCode::PAYMENT_REQUIRED {
            // 注意：这里没消费 body —— 外层会重新调用一次拿 body，但 Server 此时
            // current 账号没变（我们没 switch），第二次调返回相同结果。可接受。
            return Ok(None);
        }

        // peek 第一个 chunk，看是否限额（限额 frame 通常 <2KB，第一个 chunk 一定能拿到）
        let mut stream = mini_resp.bytes_stream();
        let first_chunk = match stream.next().await {
            Some(Ok(c)) => c,
            Some(Err(e)) => {
                return Err(format!("silent_retry: 读首 chunk 失败: {}", e));
            }
            None => Bytes::new(),
        };

        let peek_lower = String::from_utf8_lossy(&first_chunk).to_lowercase();
        let is_rate_limit = PER_ACCOUNT_LIMIT_KEYWORDS
            .iter()
            .any(|kw| peek_lower.contains(kw));

        if is_rate_limit && attempt < max_retries {
            println!(
                "[Proxy] silent_retry: client HTTP 响应限额，切号重试 ({}/{})",
                attempt + 1,
                max_retries
            );
            // 调 Server /switch；失败也继续 retry（也许 Server 自己切了号了）
            if let Err(e) = call_remote_switch_silently(state).await {
                eprintln!("[Proxy] silent_retry: /switch 调用失败: {}", e);
            }
            // 把这次的 stream 丢掉，下一轮重 forward
            drop(stream);
            // 给 Server 一点时间把 current 切完毕 + token 同步
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            continue;
        }

        // 不限额，或最后一次尝试 —— 把 first_chunk 当 prefix，剩余 stream 续上
        let rest = stream.boxed();
        let resp = build_stream_response_from_parts(
            status,
            headers,
            first_chunk,
            rest,
            None,
            None,
            // In client mode the remote Server owns account selection; the
            // local client must not guess an account for this response. The
            // Server-side proxy observes the upstream response instead.
            None,
        );
        if is_rate_limit {
            println!(
                "[Proxy] silent_retry: max_retries={} 用完仍限额，把最后一次响应透回 codex",
                max_retries
            );
        }
        return Ok(Some(resp));
    }
    unreachable!("retry loop 总要返回")
}

/// 调 Server /switch 让它切换 current 账号。
/// silent_retry 用，不暴露错误细节给上层（已经在 log 里打了）。
async fn call_remote_switch_silently(state: &ProxyState) -> Result<(), String> {
    let (primary, fallback, secret, cur_id) = {
        let s = state.store.lock().map_err(|e| e.to_string())?;
        (
            s.settings.remote_server_url.clone(),
            s.settings.remote_server_url_fallback.clone(),
            s.settings.remote_shared_secret.clone(),
            s.current.clone(),
        )
    };
    if secret.is_empty() {
        return Err("未配置 remote_shared_secret".to_string());
    }
    let base = crate::remote_client::resolve_base_url(&primary, &fallback)
        .await
        .map_err(|e| format!("resolve_base_url: {}", e))?;
    let outcome = request_remote_quota_switch(
        &base,
        &secret,
        cur_id.as_deref(),
        "silent retry: client HTTP usage_limit_reached",
    )
    .await?;
    if outcome.switched {
        println!(
            "[Proxy] silent_retry: Server 已切到 {} ({})",
            outcome.name.clone().unwrap_or_else(|| "?".to_string()),
            outcome
                .current
                .clone()
                .unwrap_or_else(|| "(unknown id)".to_string())
        );
    } else {
        println!(
            "[Proxy] silent_retry: Server switch returned switched=false（可能全部 exhausted）"
        );
    }
    Ok(())
}

/// client 模式回退路径：当 Server 不可达或 Server 告知无可用账号时，尝试使用本机账号直连上游。
/// - 挑一个未封号且有额度的本地账号
/// - 本地 store.current 切到该账号（标记切号来源 RemoteFallback）
/// - 用其 token 直接打 OpenAI 上游
/// 若本机无可用账号则返回 None
async fn try_local_fallback(
    state: &ProxyState,
    method: &hyper::Method,
    path_and_query: &str,
    req_headers: &hyper::HeaderMap,
    body: &Bytes,
    session_key: Option<&str>,
) -> Option<Response<ProxyBody>> {
    let PickResult::Found { id, token } = pick_next_account(state) else {
        eprintln!("[Proxy] 本地回退失败：无可用账号");
        return None;
    };

    // 把本机 current 切到回退账号（也顺便写 auth.json 以便 UI/其它进程感知）
    if let Err(e) = do_switch(state, &id, SwitchReason::RemoteFallback) {
        eprintln!("[Proxy] 本地回退切号失败: {}", e);
        return None;
    }

    // 根据 token 形态路由上游（Relay 类型 sk- 不以 eyJ 开头，is_chatgpt 自然 false）
    let is_chatgpt = token.starts_with("eyJ");
    let relay_base_url = account_relay_base_url(state, &id);
    let (upstream_url, upstream_host) =
        get_upstream(is_chatgpt, relay_base_url.as_deref(), path_and_query);
    let base_headers = build_upstream_headers(req_headers, &upstream_host);
    // 切号到新账号 → prompt_cache_key 拼 account_id + 剥 x-codex-turn-state
    let body_for_new = rewrite_prompt_cache_key(body, &id);
    let headers_no_ts = headers_without_turn_state(&base_headers);
    match forward_and_bootstrap(
        state,
        method,
        &upstream_url,
        &headers_no_ts,
        &body_for_new,
        &token,
        session_key,
    )
    .await
    {
        BootstrappedForward::Ok(resp) => {
            println!("[Proxy] 本地回退转发成功");
            Some(resp)
        }
        BootstrappedForward::RateLimit => {
            // 回退账号也限额：交回 None 让上层报错（None 时 Server 路径会返回 Server 的 402/原错误）
            println!("[Proxy] 本地回退账号也已限额");
            mark_current_quota_depleted(state);
            None
        }
        BootstrappedForward::Capacity => {
            println!("[Proxy] 本地回退碰到全局容量满（不是单号问题）");
            None
        }
        BootstrappedForward::Banned => {
            println!("[Proxy] 本地回退账号疑似封号");
            mark_current_banned(state);
            None
        }
        BootstrappedForward::Unauthorized => {
            // 回退号 401：多半只是 access_token 过期（pick_next 给的是旧 token，没刷新）。
            // do_switch 后它已是 current，先静默刷新再重试一次；只有明确登出 / 缺 rt 才标记，
            // 网络 / 瞬时一律不标，避免把 rt 健康的好号误判成"过期"。
            match silent_refresh_current(state).await {
                SilentRefreshOutcome::Refreshed(fresh) => {
                    match forward_and_bootstrap(
                        state,
                        method,
                        &upstream_url,
                        &headers_no_ts,
                        &body_for_new,
                        &fresh,
                        session_key,
                    )
                    .await
                    {
                        BootstrappedForward::Ok(resp) => {
                            println!("[Proxy] 本地回退账号刷新后转发成功");
                            Some(resp)
                        }
                        _ => {
                            println!("[Proxy] 本地回退账号刷新后仍 401（瞬时），不标记");
                            None
                        }
                    }
                }
                SilentRefreshOutcome::LoggedOut => {
                    println!("[Proxy] 本地回退账号已登出/RT 轮换，标记 is_logged_out");
                    if let Ok(mut store) = state.store.lock() {
                        if let Some(acc) = store.accounts.get_mut(&id) {
                            acc.is_logged_out = true;
                            let _ = store.save();
                        }
                    }
                    None
                }
                SilentRefreshOutcome::NoRefreshToken => {
                    println!("[Proxy] 本地回退账号缺 refresh_token，标记 is_token_invalid");
                    if let Ok(mut store) = state.store.lock() {
                        if let Some(acc) = store.accounts.get_mut(&id) {
                            acc.is_token_invalid = true;
                            let _ = store.save();
                        }
                    }
                    None
                }
                SilentRefreshOutcome::OtherError(e) => {
                    println!("[Proxy] 本地回退账号刷新瞬时失败（{}），不标记", e);
                    None
                }
            }
        }
        BootstrappedForward::Failed(e) => {
            eprintln!("[Proxy] 本地回退转发失败: {}", e);
            None
        }
    }
}

async fn forward_with_token(
    state: &ProxyState,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    token: &str,
) -> Result<reqwest::Response, String> {
    let is_chatgpt = url::Url::parse(upstream_url)
        .ok()
        .is_some_and(|url| url.host_str() == Some(CHATGPT_HOST));
    let (client, route) = if is_chatgpt {
        (&state.chatgpt_http_client, "chatgpt_http1")
    } else {
        (&state.client, "shared")
    };
    // The catalog is large and Codex gives its refresh only a short timeout.
    // Decode gzip explicitly; the passthrough clients have no response decoder.
    let compressed_catalog = is_chatgpt_models_request(method, upstream_url, base_headers);
    if compressed_catalog {
        let mut headers = base_headers.clone();
        headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        let response = forward_with_client(
            state,
            client,
            route,
            method,
            upstream_url,
            &headers,
            body,
            token,
        )
        .await?;
        decode_models_response(response).await
    } else {
        forward_with_client(
            state,
            client,
            route,
            method,
            upstream_url,
            base_headers,
            body,
            token,
        )
        .await
    }
}

fn is_chatgpt_models_request(
    method: &Method,
    raw: &str,
    headers: &reqwest::header::HeaderMap,
) -> bool {
    method == Method::GET
        && !headers.contains_key(reqwest::header::RANGE)
        && url::Url::parse(raw).ok().is_some_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some(CHATGPT_HOST)
                && url.port_or_known_default() == Some(443)
                && url.path() == "/backend-api/codex/models"
        })
}

const MODELS_COMPRESSED_LIMIT: usize = 2 * 1024 * 1024;
const MODELS_DECODED_LIMIT: usize = 4 * 1024 * 1024;

fn decode_models_gzip(raw: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut decoded = Vec::new();
    flate2::read::MultiGzDecoder::new(raw)
        .take(MODELS_DECODED_LIMIT as u64 + 1)
        .read_to_end(&mut decoded)
        .map_err(|error| format!("Invalid gzip model catalog: {error}"))?;
    if decoded.len() > MODELS_DECODED_LIMIT {
        return Err("Decoded model catalog exceeds size limit".into());
    }
    Ok(decoded)
}

fn normalize_decoded_models_headers(headers: &mut reqwest::header::HeaderMap) {
    headers.remove(reqwest::header::CONTENT_ENCODING);
    headers.remove(reqwest::header::CONTENT_LENGTH);
    // Decoding changes representation bytes, so a strong upstream ETag can only
    // remain a weak validator for the JSON sent to the client.
    if let Some(etag) = headers
        .get(reqwest::header::ETAG)
        .filter(|value| value.as_bytes().starts_with(b"\""))
    {
        let mut weak = b"W/".to_vec();
        weak.extend_from_slice(etag.as_bytes());
        if let Ok(value) = HeaderValue::from_bytes(&weak) {
            headers.insert(reqwest::header::ETAG, value);
        }
    }
}

async fn decode_models_response(
    mut response: reqwest::Response,
) -> Result<reqwest::Response, String> {
    if response.status() == StatusCode::NOT_MODIFIED {
        // A 304 updates cached metadata, not a body. Keep it consistent with the
        // decoded catalog, including when the server omits Content-Encoding.
        normalize_decoded_models_headers(response.headers_mut());
        return Ok(response);
    }
    if response.status().is_informational() || matches!(response.status().as_u16(), 204 | 205) {
        return Ok(response);
    }
    let mut encodings = response
        .headers()
        .get_all(reqwest::header::CONTENT_ENCODING)
        .iter();
    let encoding = match encodings.next() {
        None => "identity",
        Some(value) => value
            .to_str()
            .map_err(|_| "Invalid model catalog content encoding")?
            .trim(),
    };
    let gzip = encoding.eq_ignore_ascii_case("gzip");
    if encodings.next().is_some() || (!gzip && !encoding.eq_ignore_ascii_case("identity")) {
        return Err("Unsupported model catalog content encoding".into());
    }
    if gzip
        && (response.status() == StatusCode::PARTIAL_CONTENT
            || response
                .headers()
                .contains_key(reqwest::header::CONTENT_RANGE))
    {
        return Err("Cannot decode a partial model catalog".into());
    }
    let mut builder = Response::builder()
        .status(response.status())
        .version(response.version());
    let mut headers = response.headers().clone();
    if gzip {
        normalize_decoded_models_headers(&mut headers);
    }
    *builder
        .headers_mut()
        .ok_or("Cannot build model catalog response")? = headers;
    let limit = if gzip {
        MODELS_COMPRESSED_LIMIT
    } else {
        MODELS_DECODED_LIMIT
    };
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err("Model catalog exceeds size limit".into());
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.without_url().to_string())?
    {
        if raw.len().saturating_add(chunk.len()) > limit {
            return Err("Model catalog exceeds size limit".into());
        }
        raw.extend_from_slice(&chunk);
    }
    let body = if gzip { decode_models_gzip(&raw)? } else { raw };
    builder
        .body(body)
        .map(reqwest::Response::from)
        .map_err(|error| error.to_string())
}

async fn forward_chat_inbound_with_token(
    state: &ProxyState,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    token: &str,
) -> Result<reqwest::Response, String> {
    forward_with_client(state, &state.chatgpt_http_client, "chat_http1", method, upstream_url, base_headers, body, token).await
}

async fn forward_with_client(
    state: &ProxyState,
    client: &Client,
    route: &str,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    token: &str,
) -> Result<reqwest::Response, String> {
    let mut headers = base_headers.clone();
    let pinned_id=headers.remove(pinned_text::PIN_HEADER).and_then(|v|v.to_str().ok().map(str::to_string));
    let pin_request_id=headers.remove(pinned_text::REQUEST_HEADER).and_then(|v|v.to_str().ok().and_then(|s|uuid::Uuid::parse_str(s).ok()));
    let chat_account_id = headers.remove("x-switcher-chat-account-id").filter(|_|route == "chat_http1").and_then(|v|v.to_str().ok().map(str::to_string));
    let explicit_id = pinned_id.as_deref().or(chat_account_id.as_deref());
    let chatgpt_account_id = if let Some(id)=explicit_id {
        state.store.lock().ok().and_then(|s|s.accounts.get(id).and_then(|a|AccountStore::extract_account_id(&a.auth_json)))
    } else { chatgpt_account_id_for_token(state, token) };
    bind_reqwest_upstream_identity(&mut headers, token, chatgpt_account_id.as_deref());
    let resolved_account_id = pinned_id.clone().or(chat_account_id).or_else(|| egress_account_id_for_token(state, token));
    let identity = client_identity_for_account(state, resolved_account_id.as_deref());
    unify_client_identity_headers(&mut headers, &identity);
    let unified_body = std::str::from_utf8(body)
        .ok()
        .and_then(|text| unify_client_identity_body(text, &identity))
        .map(Bytes::from);
    let body = unified_body.as_ref().unwrap_or(body);

    println!("[Proxy] → upstream: {} {}", method, upstream_url);
    let request_id = if pinned_id.is_some() || route == "chat_http1" { pin_request_id.unwrap_or_else(uuid::Uuid::new_v4) } else { uuid::Uuid::new_v4() };
    if url::Url::parse(upstream_url).ok().is_some_and(|u|u.path().contains("/responses") || u.path().ends_with("/chat/completions")) {
        let account_id = resolved_account_id.clone();
        let model=request_model(body).or_else(||decode_request_body_for_routing(base_headers,body).ok().and_then(|body|request_model(&body)));
        pinned_text::log(&request_id.to_string(),account_id.as_deref(),model.as_deref(),pinned_id.is_some(),None);
        crate::concurrency::annotate_current(model.as_deref(),account_id.as_deref(),concurrency_account_meta(state,account_id.as_deref()));
        headers.remove(ACCOUNT_ROUTING_OVERRIDE_HEADER);
        if token.starts_with("eyJ") {
            if let Some(id) = account_id.as_deref() {
                if let Some(override_val) = routing_override_for_account(state, id) {
                    if let Ok(hv) = reqwest::header::HeaderValue::from_str(&override_val) {
                        headers.insert(
                            reqwest::header::HeaderName::from_static(ACCOUNT_ROUTING_OVERRIDE_HEADER),
                            hv,
                        );
                    }
                }
                throttle_account(state, id).await;
            }
        }
        if let Some(key)=serde_json::from_slice::<serde_json::Value>(body).ok().or_else(||decode_request_body_for_routing(base_headers,body).ok().and_then(|b|serde_json::from_slice(&b).ok())).and_then(|v|v.get("prompt_cache_key").and_then(|k|k.as_str()).map(str::to_string)) {
            crate::concurrency::session_current(&key);
        }
    }
    let effective_client = if token.starts_with("eyJ") {
        match chatgpt_http_client_for_account(state, resolved_account_id.as_deref()) {
            Ok(c) => c,
            Err(err) => {
                if let Some(aid) = resolved_account_id.as_deref() {
                    record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &err);
                }
                return Err(err);
            }
        }
    } else {
        client.clone()
    };
    let started = std::time::Instant::now();
    println!("[ProxyTransport] id={} phase=send route={} body_bytes={}", request_id, route, body.len());
    let result = effective_client
        .request(
            reqwest::Method::from_bytes(method.as_str().as_bytes())
                .unwrap_or(reqwest::Method::POST),
            upstream_url,
        )
        .headers(headers)
        .body(body.to_vec())
        .send()
        .await;
    match result {
        Ok(response) => {
            if token.starts_with("eyJ") {
                if let Some(aid) = resolved_account_id.as_deref() {
                    clear_proxy_node_failure(&state.store, Some(&state.app_handle), aid);
                }
            }
            println!("[ProxyTransport] id={} phase=headers route={} elapsed_ms={} status={} version={:?}", request_id, route, started.elapsed().as_millis(), response.status().as_u16(), response.version());
            Ok(response)
        }
        Err(error) => {
            let err_str = error.to_string();
            let message = format!("转发请求失败: {}", err_str);
            if token.starts_with("eyJ")
                && (error.is_connect() || error.is_timeout() || is_proxy_connect_error(&err_str))
            {
                if let Some(aid) = resolved_account_id.as_deref() {
                    record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &err_str);
                }
            }
            eprintln!("[ProxyTransport] id={} phase=send_error route={} elapsed_ms={} connect={} timeout={} detail={:?}", request_id, route, started.elapsed().as_millis(), error.is_connect(), error.is_timeout(), error.without_url());
            Err(message)
        }
    }
}

// ────────────────────────────────────────────────────────────────
// SSE bootstrap：在把字节下发给 codex 前嗅探流前缀，确认不是限额/封号错误。
// 模式来自 CLIProxyAPI（conductor.go::readStreamBootstrap），针对 Codex 收紧到
// "看到首个真正的内容事件（output_text.delta / output_item.added / ...）"
// 才算 commit。期间出现 response.failed + rate_limit/usage_limit 关键词 →
// 触发切号重发，codex 那头一字节都没收到，无损。
// ────────────────────────────────────────────────────────────────

/// SSE bootstrap 默认上限（settings 没配时的兜底）
const DEFAULT_BOOTSTRAP_BYTE_CAP: usize = 32 * 1024;
const DEFAULT_BOOTSTRAP_TIME_CAP_MS: u64 = 8000;

/// 从 store 读 bootstrap 上限；没读到（锁失败）就用默认值
fn read_bootstrap_caps(state: &ProxyState) -> (usize, u64) {
    state
        .store
        .lock()
        .map(|s| {
            let b = if s.settings.proxy_bootstrap_byte_cap > 0 {
                s.settings.proxy_bootstrap_byte_cap
            } else {
                DEFAULT_BOOTSTRAP_BYTE_CAP
            };
            let t = if s.settings.proxy_bootstrap_time_cap_ms > 0 {
                s.settings.proxy_bootstrap_time_cap_ms
            } else {
                DEFAULT_BOOTSTRAP_TIME_CAP_MS
            };
            (b, t)
        })
        .unwrap_or((DEFAULT_BOOTSTRAP_BYTE_CAP, DEFAULT_BOOTSTRAP_TIME_CAP_MS))
}

type ByteStream = futures_util::stream::BoxStream<'static, Result<Bytes, reqwest::Error>>;

enum SseBootstrap {
    /// 安全可下发：已看到内容事件，或缓冲达到上限/超时，让流继续走
    Ready { prefix: Bytes, rest: ByteStream },
    /// 流前缀里检测到 per-account 限额事件 → 切号重发
    RateLimitInStream,
    /// 流前缀里检测到 global 容量满事件 → 同号 backoff retry，不切号
    CapacityInStream,
    /// 流前缀里检测到封号事件 → 切号重发
    BannedInStream,
}

fn is_sse_response(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase().contains("event-stream"))
        .unwrap_or(false)
}

/// 检测前缀里有没有错误事件 + 是 per-account 限额 / global 容量满 / 都不是
enum SseErrorClass {
    None,
    PerAccountLimit,
    GlobalCapacity,
}

fn classify_sse_error(buf: &[u8]) -> SseErrorClass {
    let s = String::from_utf8_lossy(buf).to_lowercase();
    let in_failure = s.contains("event: response.failed")
        || s.contains("event: error")
        || s.contains("\"type\":\"response.failed\"")
        || s.contains("\"type\":\"error\"");
    if !in_failure {
        return SseErrorClass::None;
    }
    // 注意先判 per-account（更具体），再判 global capacity（更通用）。
    // 若同时命中两类（极端拼接），按 per-account 处理（保守）。
    if PER_ACCOUNT_LIMIT_KEYWORDS.iter().any(|kw| s.contains(kw)) {
        return SseErrorClass::PerAccountLimit;
    }
    if GLOBAL_CAPACITY_KEYWORDS.iter().any(|kw| s.contains(kw)) {
        return SseErrorClass::GlobalCapacity;
    }
    SseErrorClass::None
}

/// 兼容老调用：任何 limit/capacity 信号都返回 true
fn sse_buf_has_rate_limit(buf: &[u8]) -> bool {
    !matches!(classify_sse_error(buf), SseErrorClass::None)
}

fn sse_buf_has_banned(buf: &[u8]) -> bool {
    let s = String::from_utf8_lossy(buf).to_lowercase();
    let in_failure = s.contains("event: response.failed")
        || s.contains("event: error")
        || s.contains("\"type\":\"response.failed\"")
        || s.contains("\"type\":\"error\"");
    if !in_failure {
        return false;
    }
    BANNED_KEYWORDS.iter().any(|kw| s.contains(kw))
}

/// 是否看到了首个"真内容"事件 —— 看到这个就 commit，让流走出去。
/// Codex Responses API 的内容事件名（不含 response.created / response.in_progress）。
fn sse_buf_has_content_event(buf: &[u8]) -> bool {
    let s = String::from_utf8_lossy(buf);
    s.contains("event: response.output_text.delta")
        || s.contains("event: response.output_item.added")
        || s.contains("event: response.content_part.added")
        || s.contains("event: response.reasoning_summary_text.delta")
        || s.contains("event: response.reasoning_text.delta")
        || s.contains("event: response.completed")
        || s.contains("\"type\":\"response.output_text.delta\"")
        || s.contains("\"type\":\"response.output_item.added\"")
        || s.contains("\"type\":\"response.content_part.added\"")
        || s.contains("\"type\":\"response.completed\"")
}

async fn read_sse_bootstrap(
    mut stream: ByteStream,
    byte_cap: usize,
    time_cap_ms: u64,
) -> SseBootstrap {
    let mut buf = Vec::<u8>::new();
    let started = std::time::Instant::now();
    let time_cap = std::time::Duration::from_millis(time_cap_ms);

    loop {
        if buf.len() >= byte_cap {
            return SseBootstrap::Ready {
                prefix: Bytes::from(buf),
                rest: stream,
            };
        }
        let elapsed = started.elapsed();
        if elapsed >= time_cap {
            return SseBootstrap::Ready {
                prefix: Bytes::from(buf),
                rest: stream,
            };
        }
        let next = match tokio::time::timeout(time_cap - elapsed, stream.next()).await {
            Ok(item) => item,
            Err(_) => {
                return SseBootstrap::Ready {
                    prefix: Bytes::from(buf),
                    rest: stream,
                };
            }
        };
        let chunk = match next {
            Some(Ok(c)) => c,
            // 上游错误：把已缓冲部分原样下发，让 build_stream_response_from_parts
            // 正常完成（错误会在尾部触发 stream 结束）。
            Some(Err(_)) => {
                return SseBootstrap::Ready {
                    prefix: Bytes::from(buf),
                    rest: stream,
                };
            }
            None => {
                // 流自然结束 + 没有内容事件 + 没有错误事件 → 当作空响应透传
                return SseBootstrap::Ready {
                    prefix: Bytes::from(buf),
                    rest: futures_util::stream::empty().boxed(),
                };
            }
        };
        buf.extend_from_slice(&chunk);

        // 顺序很重要：先嗅错误，再判内容事件。错误又分两类：
        //   - PerAccountLimit → 切号
        //   - GlobalCapacity  → 同号 retry
        match classify_sse_error(&buf) {
            SseErrorClass::PerAccountLimit => {
                return SseBootstrap::RateLimitInStream;
            }
            SseErrorClass::GlobalCapacity => {
                return SseBootstrap::CapacityInStream;
            }
            SseErrorClass::None => {}
        }
        if sse_buf_has_banned(&buf) {
            return SseBootstrap::BannedInStream;
        }
        if sse_buf_has_content_event(&buf) {
            return SseBootstrap::Ready {
                prefix: Bytes::from(buf),
                rest: stream,
            };
        }
    }
}

/// 转发并嗅探：上游一发回 response 立刻判定 status，再决定要不要做 bootstrap。
/// 主要给 try_switch_and_retry / try_remote_switch_and_retry / try_local_fallback /
/// 主链路成功路径复用，避免重复代码。
enum BootstrappedForward {
    /// 安全可下发的 Response（status 任意，对 200+SSE 已做过 bootstrap）
    Ok(Response<ProxyBody>),
    /// status 429 或流内 per-account 限额事件 → 调用方应该再切号重试
    RateLimit,
    /// 流内全局容量满事件 → 调用方应该 backoff retry **同号**（不切）
    Capacity,
    /// 流内封号事件 → 调用方应该标记封号并切号重试
    Banned,
    /// 401/403 token 失效 → 调用方应该 silent_refresh + 重试，不能透回 codex
    /// （否则触发 codex UnauthorizedRecovery，撞 account_id mismatch 永久失败）
    Unauthorized,
    /// 上游连接错误
    Failed(String),
}

async fn forward_and_bootstrap(
    state: &ProxyState,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    token: &str,
    session_key: Option<&str>,
) -> BootstrappedForward {
    let resp =
        match forward_with_token(state, method, upstream_url, base_headers, body, token).await {
            Ok(r) => r,
            Err(e) => return BootstrappedForward::Failed(e),
        };
    let status = resp.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return BootstrappedForward::RateLimit;
    }
    // 401/403 不能透回 codex：触发它的 UnauthorizedRecovery 会撞 account_id mismatch 永久失败
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return BootstrappedForward::Unauthorized;
    }
    let aff = make_affinity_ctx(state, session_key);
    let turn_state_ctx = make_turn_state_ctx(state, session_key, body);
    // 非 200 或非 SSE：保留旧行为，直接透传给客户端
    if status != reqwest::StatusCode::OK || !is_sse_response(&resp) {
        return BootstrappedForward::Ok(build_stream_response(
            resp,
            Some(state.tracker.clone()),
            aff,
            turn_state_ctx.clone(),
        ));
    }
    let headers = resp.headers().clone();
    let stream = resp.bytes_stream().boxed();
    let (byte_cap, time_cap_ms) = read_bootstrap_caps(state);
    match read_sse_bootstrap(stream, byte_cap, time_cap_ms).await {
        SseBootstrap::Ready { prefix, rest } => {
            BootstrappedForward::Ok(build_stream_response_from_parts(
                status,
                headers,
                prefix,
                rest,
                Some(state.tracker.clone()),
                aff,
                turn_state_ctx,
            ))
        }
        SseBootstrap::RateLimitInStream => BootstrappedForward::RateLimit,
        SseBootstrap::CapacityInStream => BootstrappedForward::Capacity,
        SseBootstrap::BannedInStream => BootstrappedForward::Banned,
    }
}

/// 把 client / local 模式下"切号 + 重发"的分支统一起来。
/// 给 status 429 路径和流内限额路径共用。
async fn dispatch_quota_switch_retry(
    state: &Arc<ProxyState>,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    session_key: Option<&str>,
    reason: SwitchReason,
) -> Option<Response<ProxyBody>> {
    let remote_arbitrates = state
        .store
        .lock()
        .map(|s| s.settings.remote_mode == "client" && !s.settings.client_owns_current)
        .unwrap_or(false);
    let remote_label = match &reason {
        SwitchReason::Http429 => "http_429",
        SwitchReason::InStreamRateLimit => "in_stream_rate_limit",
        SwitchReason::InStreamBanned => "in_stream_banned",
        _ => "http_429",
    };

    for _ in 0..2 {
        if let Some(_switch_guard) = SwitchGuard::try_acquire(&state.switching) {
            if remote_arbitrates {
                if let Some(resp) = try_remote_switch_and_retry(
                    state,
                    method,
                    upstream_url,
                    base_headers,
                    body,
                    session_key,
                    remote_label,
                )
                .await
                {
                    return Some(resp);
                }
                println!("[Proxy] client 远端切号无果，降级本地 try_switch_and_retry 兜底");
            }
            return try_switch_and_retry(
                state,
                method,
                upstream_url,
                base_headers,
                body,
                session_key,
                reason,
            )
            .await;
        }

        // A concurrent switch may include network arbitration and SSE bootstrap;
        // 500 ms is too short and leaked a fatal usage_limit_reached to Desktop.
        println!("[Proxy] 等待并发切号完成后重试限额请求");
        if !SwitchGuard::wait_until_idle(&state.switching, QUOTA_SWITCH_WAIT).await {
            return Some(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "account switch still in progress; retry shortly",
            ));
        }
        if let Ok((token, _)) = get_current_token(state).await {
            let current = state.store.lock().ok().and_then(|s| s.current.clone());
            let retry_body = current
                .as_deref()
                .map(|id| rewrite_prompt_cache_key(body, id))
                .unwrap_or_else(|| body.clone());
            let retry_headers = headers_without_turn_state(base_headers);
            match forward_and_bootstrap(
                state,
                method,
                upstream_url,
                &retry_headers,
                &retry_body,
                &token,
                session_key,
            )
            .await
            {
                BootstrappedForward::Ok(resp) => return Some(resp),
                BootstrappedForward::RateLimit => {
                    if let Some(id) = current.as_deref() {
                        mark_account_quota_depleted(state, id);
                    }
                }
                _ => {}
            }
        }
        // The winner's replacement also failed: take the released guard and
        // perform a real switch, instead of returning the original quota error.
    }
    Some(error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        "account switch contention; retry shortly",
    ))
}

/// 用于把"该请求归属于哪个 session、用了哪个号"信息传到响应解析末尾，
/// 让 end_signal 在看到 cached_tokens>0 时把 binding 记进 SessionAffinity，
/// 并被动监测空响应（HTTP 200 但无正文/无 response.completed）。
#[derive(Clone)]
struct AffinityCtx {
    affinity: Arc<SessionAffinity>,
    session_key: Option<String>,
    account_id: String,
    store: Arc<Mutex<AccountStore>>,
    app_handle: Option<tauri::AppHandle>,
    proxy_state: Option<Arc<ProxyState>>,
}

/// Metadata carried to the response boundary for turn-state observation and
/// optional local-worker replay caching.
#[derive(Clone)]
struct TurnStateCtx {
    monitor: Arc<TurnStateMonitor>,
    account_id: String,
    model: String,
    session_key: Option<String>,
    cache_key: Option<String>,
    source: String,
}

/// 切号到新账号时调用：把 body 里的 `prompt_cache_key` 后缀拼上当前 account_id。
/// codex CLI/App 默认用 `conversation_id` 当 prompt_cache_key（codex-rs/core/src/client.rs:699）
/// —— 不区分账号。账号 A 写过 cache 后，切到 B 拿同样 key 命中的 cache 在 OpenAI
/// user-shard 里根本不存在，造成 cache miss。
///
/// 拼上 `::<account_id>` 后缀让 cache 按账号天然隔离：
///   - 同号请求保持原 key（cache 持续命中）
///   - 切到新号自动用新 key（OpenAI 那边 cold cache 一轮，下一轮起 warm）
///
/// 注意：只在切号 retry 路径调用。第一次发请求时不动，让 codex 自己原始的
/// conversation_id 走（codex 重启会重新生成 conversation_id，自动带换号语义）。
fn rewrite_prompt_cache_key(body: &Bytes, account_id: &str) -> Bytes {
    if account_id.is_empty() {
        return body.clone();
    }
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.clone();
    };
    let Some(obj) = v.as_object_mut() else {
        return body.clone();
    };
    let new_key = match obj.get("prompt_cache_key").and_then(|x| x.as_str()) {
        Some(orig) if !orig.is_empty() => format!("{}::{}", orig, account_id),
        _ => format!("acc::{}", account_id),
    };
    obj.insert(
        "prompt_cache_key".to_string(),
        serde_json::Value::String(new_key),
    );
    match serde_json::to_vec(&v) {
        Ok(s) => Bytes::from(s),
        Err(_) => body.clone(),
    }
}

fn make_affinity_ctx(state: &ProxyState, session_key: Option<&str>) -> Option<AffinityCtx> {
    let aid = state.store.lock().ok().and_then(|s| s.current.clone())?;
    Some(AffinityCtx {
        affinity: state.session_affinity.clone(),
        session_key: session_key.map(str::to_string),
        account_id: aid,
        store: state.store.clone(),
        app_handle: Some(state.app_handle.clone()),
        proxy_state: None,
    })
}

fn make_pinned_affinity_ctx(state: &ProxyState, account_id: &str) -> AffinityCtx {
    AffinityCtx {
        affinity: state.session_affinity.clone(),
        session_key: None,
        account_id: account_id.to_string(),
        store: state.store.clone(),
        app_handle: Some(state.app_handle.clone()),
        proxy_state: None,
    }
}

const AUTO_DISABLE_TEXT_EMPTY_STREAK: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RiskSignalKind {
    SilentEmpty,
    ServerOverloaded,
}

/// 判断一条 HTTP 200 SSE 响应是否为「静默空响应」（仅含 response.created，无正文、无 completed、无 error 事件）。
fn is_silent_empty_sse_response(buf: &[u8]) -> bool {
    let s = String::from_utf8_lossy(buf);
    if !s.contains("response.created") {
        return false;
    }
    if s.contains("response.completed")
        || s.contains("response.output_text.delta")
        || s.contains("response.function_call_arguments.delta")
        || s.contains("event: error")
        || s.contains("\"type\":\"error\"")
        || s.contains("\"type\": \"error\"")
    {
        return false;
    }
    true
}

/// 判断一条 HTTP 200 SSE 响应是否为上游流内 `server_is_overloaded` / `server_overloaded` / `Selected model is at capacity` 拒绝（风控/过载号常见伪装错误）。
fn is_sse_server_overloaded(buf: &[u8]) -> bool {
    let s = String::from_utf8_lossy(buf);
    if s.contains("response.completed") || s.contains("response.output_text.delta") {
        return false;
    }
    let lower = s.to_lowercase();
    lower.contains("server_is_overloaded")
        || lower.contains("server_overloaded")
        || lower.contains("our servers are currently overloaded")
        || lower.contains("selected model is at capacity")
        || lower.contains("model_at_capacity")
        || lower.contains("policy_capacity_unavailable")
        || lower.contains("is at capacity")
}

/// 仅对已标记风控/过载的 ChatGPT OAuth 账号返回 `x-openai-account-routing-override` 值（默认 `us_cr`）；
/// 健康账号返回 `None`，不附加该请求头。
fn account_proxy_node_name(state: &ProxyState, account_id: Option<&str>) -> Option<String> {
    let aid = account_id?;
    state.store.lock().ok().and_then(|s| {
        let acc = s.accounts.get(aid)?;
        if !acc.is_chatgpt_oauth() {
            return None;
        }
        acc.proxy_node
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

/// 按账号（邮箱 + 绑定出口节点）返回独立 HTTP/1.1 Client，杜绝不同邮箱复用同一条 TCP/TLS Keep-Alive 连接；
/// 未绑定节点（`None`）时走默认系统/Clash 路由，但仍按邮箱隔离连接池；
/// 已绑定但本地节点表缺失时 fail-closed 返回错误，绝不静默回退默认 IP。
fn chatgpt_http_client_for_account(
    state: &ProxyState,
    account_id: Option<&str>,
) -> Result<Client, String> {
    let email_key = account_id
        .and_then(|aid| {
            state.store.lock().ok().and_then(|s| {
                s.accounts.get(aid).map(|acc| {
                    crate::proxy_nodes::normalize_email_key(&acc.name)
                        .unwrap_or_else(|| aid.to_string())
                })
            })
        })
        .unwrap_or_else(|| "__default__".to_string());
    let node_name = account_proxy_node_name(state, account_id);
    let route_key = match node_name.as_deref() {
        Some(node) => {
            let Some(proxy_url) = crate::proxy_nodes::proxy_url_for(node) else {
                return Err(format!(
                    "账号绑定的出口节点 {} 不在本地节点表 nodes.json 中（fail-closed，禁止回退默认 IP）",
                    node
                ));
            };
            proxy_url
        }
        None => {
            if email_key == "__default__" {
                return Ok(state.chatgpt_http_client.clone());
            }
            "default".to_string()
        }
    };
    let cache_key = format!("{email_key}|{route_key}");
    if let Ok(cache) = state.account_proxy_clients.lock() {
        if let Some(client) = cache.get(&cache_key) {
            return Ok(client.clone());
        }
    }
    let mut builder = Client::builder().http1_only();
    if route_key != "default" {
        let proxy = reqwest::Proxy::all(&route_key)
            .map_err(|e| format!("proxy node ({route_key}) invalid: {e}"))?;
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .map_err(|e| format!("proxy client ({cache_key}) build failed: {e}"))?;
    if let Ok(mut cache) = state.account_proxy_clients.lock() {
        cache.insert(cache_key, client.clone());
    }
    Ok(client)
}

async fn connect_ws_for_account(
    state: &ProxyState,
    account_id: Option<&str>,
    req: tungstenite::http::Request<()>,
) -> Result<
    (
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tungstenite::http::Response<Option<Vec<u8>>>,
    ),
    String,
> {
    let Some(node_name) = account_proxy_node_name(state, account_id) else {
        return tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| e.to_string());
    };
    let Some(proxy_port) = crate::proxy_nodes::proxy_port_for(&node_name) else {
        let err = format!(
            "账号绑定的出口节点 {} 不在本地节点表 nodes.json 中（fail-closed，禁止回退默认 IP）",
            node_name
        );
        if let Some(aid) = account_id {
            record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &err);
        }
        return Err(err);
    };
    let uri = req.uri();
    let host = uri
        .host()
        .ok_or_else(|| format!("websocket uri missing host: {uri}"))?
        .to_string();
    let port = uri.port_u16().unwrap_or_else(|| {
        if uri.scheme_str() == Some("ws") {
            80
        } else {
            443
        }
    });
    let tcp = match crate::proxy_nodes::connect_via_socks5(proxy_port, &host, port).await {
        Ok(tcp) => tcp,
        Err(err) => {
            if let Some(aid) = account_id {
                record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &err);
            }
            return Err(err);
        }
    };
    match tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None).await {
        Ok(ws) => {
            if let Some(aid) = account_id {
                clear_proxy_node_failure(&state.store, Some(&state.app_handle), aid);
            }
            Ok(ws)
        }
        Err(e) => {
            let err = format!(
                "proxy node {node_name} (127.0.0.1:{proxy_port}) ws handshake failed: {e}"
            );
            if let Some(aid) = account_id {
                record_proxy_node_failure(&state.store, Some(&state.app_handle), aid, &err);
            }
            Err(err)
        }
    }
}

fn is_proxy_connect_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("tls handshake eof")
        || lower.contains("error trying to connect")
        || lower.contains("tcp connect error")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("socks5")
        || lower.contains("fail-closed")
        || lower.contains("proxy node")
        || lower.contains("ssl_error_syscall")
        || lower.contains("unexpected eof")
}

fn short_proxy_error_reason(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_prefix("转发请求失败:")
        .unwrap_or(raw.trim())
        .trim();
    const MAX_CHARS: usize = 160;
    if trimmed.chars().count() <= MAX_CHARS {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(MAX_CHARS).collect();
        s.push('…');
        s
    }
}

fn record_proxy_node_failure(
    store: &Arc<Mutex<AccountStore>>,
    app_handle: Option<&tauri::AppHandle>,
    account_id: &str,
    reason: &str,
) {
    if account_id.is_empty() {
        return;
    }
    let short_reason = short_proxy_error_reason(reason);
    let mut changed = false;
    if let Ok(mut s) = store.lock() {
        if let Some(acc) = s.accounts.get_mut(account_id) {
            if acc.is_chatgpt_oauth()
                && acc
                    .proxy_node
                    .as_deref()
                    .is_some_and(|n| !n.trim().is_empty())
            {
                acc.proxy_error_streak = acc.proxy_error_streak.saturating_add(1);
                acc.last_proxy_error_at = Some(Utc::now().timestamp());
                acc.last_proxy_error = Some(short_reason);
                changed = true;
                let _ = s.save();
            }
        }
    }
    if changed {
        if let Some(app) = app_handle {
            let _ = app.emit("accounts-updated", ());
        }
    }
}

fn clear_proxy_node_failure(
    store: &Arc<Mutex<AccountStore>>,
    app_handle: Option<&tauri::AppHandle>,
    account_id: &str,
) {
    if account_id.is_empty() {
        return;
    }
    let mut changed = false;
    if let Ok(mut s) = store.lock() {
        if let Some(acc) = s.accounts.get_mut(account_id) {
            if acc.proxy_error_streak > 0
                || acc.last_proxy_error_at.is_some()
                || acc.last_proxy_error.is_some()
            {
                acc.proxy_error_streak = 0;
                acc.last_proxy_error_at = None;
                acc.last_proxy_error = None;
                changed = true;
                let _ = s.save();
            }
        }
    }
    if changed {
        if let Some(app) = app_handle {
            let _ = app.emit("accounts-updated", ());
        }
    }
}

fn routing_override_for_account(state: &ProxyState, account_id: &str) -> Option<String> {
    state.store.lock().ok().and_then(|s| {
        let acc = s.accounts.get(account_id)?;
        if !acc.is_chatgpt_oauth() {
            return None;
        }
        // 仅在账号显式手动配置了 routing_override 时才发送该非标准头，不再自动注入 us_cr。
        acc.routing_override
            .clone()
            .filter(|v| !v.trim().is_empty())
    })
}

fn apply_ws_routing_override(
    state: &ProxyState,
    token: &str,
    headers: &mut tungstenite::http::HeaderMap,
) {
    headers.remove(ACCOUNT_ROUTING_OVERRIDE_HEADER);
    if !token.starts_with("eyJ") {
        return;
    }
    let Some(aid) = account_store_id_for_token(state, token) else {
        return;
    };
    if let Some(val) = routing_override_for_account(state, &aid) {
        if let Ok(hv) = HeaderValue::from_str(&val) {
            headers.insert(HeaderName::from_static(ACCOUNT_ROUTING_OVERRIDE_HEADER), hv);
        }
    }
}

/// 返回 `true` 表示即使启用 `us_cr` 后仍持续失败，需自动关闭「常规切号」并切走当前号。
/// 首次命中风控阈值时先自动启用 `routing_override = Some("us_cr")` 救援，不直接踢出。
fn record_text_risk_signal(
    store: &Arc<Mutex<AccountStore>>,
    app_handle: Option<&tauri::AppHandle>,
    account_id: &str,
    kind: RiskSignalKind,
) -> bool {
    if account_id.is_empty() {
        return false;
    }
    let (rescue_threshold, disable_threshold) = match kind {
        // 不再自动写入 us_cr（非标准头易造成整池特征暴露）；仅保留连续静默空响应的自动切离保护。
        RiskSignalKind::SilentEmpty => (None, AUTO_DISABLE_TEXT_EMPTY_STREAK + 2),
        // server_is_overloaded / at capacity 只做短冷却并切走流量，不再自动关闭「常规切号」
        // 复选框（避免 OpenAI 模型高峰期把全池健康号误踢光）。
        RiskSignalKind::ServerOverloaded => (None, u32::MAX),
    };
    let kind_label = match kind {
        RiskSignalKind::SilentEmpty => "静默空响应",
        RiskSignalKind::ServerOverloaded => "server_is_overloaded",
    };
    let mut remote_sync: Option<(String, String, String, String)> = None;
    let mut changed = false;
    let mut should_switch_away = false;
    if let Ok(mut s) = store.lock() {
        let remote_cfg = if s.settings.remote_mode == "client" && !s.settings.remote_shared_secret.is_empty() {
            Some((
                s.settings.remote_server_url.clone(),
                s.settings.remote_server_url_fallback.clone(),
                s.settings.remote_shared_secret.clone(),
            ))
        } else {
            None
        };
        if let Some(acc) = s.accounts.get_mut(account_id) {
            if !acc.is_chatgpt_oauth() {
                return false;
            }
            acc.empty_response_streak = acc.empty_response_streak.saturating_add(1);
            acc.last_empty_response_at = Some(Utc::now().timestamp());
            changed = true;
            if let Some(rescue_at) = rescue_threshold {
                if acc.empty_response_streak >= rescue_at && acc.routing_override.is_none() {
                    acc.routing_override = Some(DEFAULT_RISK_ROUTING_OVERRIDE.to_string());
                    println!(
                        "[Proxy] 账号 {} 连续 {} 次 {}（疑似风控），已自动启用 us_cr 路由覆盖救援",
                        acc.name, acc.empty_response_streak, kind_label
                    );
                } else if acc.routing_override.is_some() && acc.empty_response_streak >= disable_threshold {
                    should_switch_away = true;
                    if acc.text_auto_switch_enabled {
                        acc.text_auto_switch_enabled = false;
                        acc.routing_prefs_revision = acc.routing_prefs_revision.saturating_add(1);
                        println!(
                            "[Proxy] 账号 {} 启用 us_cr 后仍连续 {} 次 {}，已自动关闭「常规切号」",
                            acc.name, acc.empty_response_streak, kind_label
                        );
                        if let Some((primary, fallback, secret)) = remote_cfg {
                            remote_sync = Some((primary, fallback, secret, account_id.to_string()));
                        }
                    }
                } else {
                    println!(
                        "[Proxy] 账号 {} 观测到 {}（连续 {} 次，疑似风控）",
                        acc.name, kind_label, acc.empty_response_streak
                    );
                }
            } else if acc.empty_response_streak >= disable_threshold {
                should_switch_away = true;
                if acc.text_auto_switch_enabled {
                    acc.text_auto_switch_enabled = false;
                    acc.routing_prefs_revision = acc.routing_prefs_revision.saturating_add(1);
                    println!(
                        "[Proxy] 账号 {} 连续 {} 次 {}，已自动关闭「常规切号」",
                        acc.name, acc.empty_response_streak, kind_label
                    );
                    if let Some((primary, fallback, secret)) = remote_cfg {
                        remote_sync = Some((primary, fallback, secret, account_id.to_string()));
                    }
                }
            } else {
                println!(
                    "[Proxy] 账号 {} 观测到 {}（连续 {} 次，按账号级 503 冷却）",
                    acc.name, kind_label, acc.empty_response_streak
                );
            }
            let _ = s.save();
        }
    }
    if changed {
        if let Some(app) = app_handle {
            let _ = app.emit("accounts-updated", ());
        }
    }
    if let Some((primary, fallback, secret, aid)) = remote_sync {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Ok(base) = crate::remote_client::resolve_base_url(&primary, &fallback).await {
                    let _ = crate::remote_client::set_rotation(&base, &secret, &aid, "text", false).await;
                }
            });
        }
    }
    should_switch_away
}

/// 流内 `server_is_overloaded` / `at capacity` 属于上游集群瞬时算力拒绝：
/// 绝不冷却、不清 session_affinity、不切号、不计空响应（避免拆碎缓存并把流量连锁打挂其他健康号），
/// 仅记日志交由客户端同号退避重试。
fn handle_server_overloaded_account(_state: &ProxyState, account_id: &str) {
    if account_id.is_empty() {
        return;
    }
    println!(
        "[Proxy] 账号 {} 触发 server_is_overloaded/capacity：不冷却、不切号、保留 session affinity（由客户端同号退避重试）",
        account_id
    );
}

/// 当被判风控的账号正好是当前激活号时，立即把该号从 session affinity 移除并自动切到下一个健康的常规切号候选。
fn switch_away_from_risk_account(state: &ProxyState, flagged_id: &str) {
    state.session_affinity.invalidate_account(flagged_id);
    let is_current = state
        .store
        .lock()
        .ok()
        .and_then(|s| s.current.clone())
        .as_deref()
        == Some(flagged_id);
    if !is_current {
        return;
    }
    if let PickResult::Found { id, .. } = pick_next_account(state) {
        if id != flagged_id {
            match do_switch(state, &id, SwitchReason::EmptyResponses) {
                Ok(()) => println!(
                    "[Proxy] 风控号 {} 已从当前账号自动切走 → {}",
                    flagged_id, id
                ),
                Err(e) => eprintln!("[Proxy] 风控号自动切走失败: {}", e),
            }
        }
    }
}

fn clear_text_empty_response(
    store: &Arc<Mutex<AccountStore>>,
    app_handle: Option<&tauri::AppHandle>,
    account_id: &str,
) {
    if account_id.is_empty() {
        return;
    }
    let mut changed = false;
    let mut remote_sync: Option<(String, String, String, String, Option<String>)> = None;
    if let Ok(mut s) = store.lock() {
        let remote_cfg = if s.settings.remote_mode == "client" && !s.settings.remote_shared_secret.is_empty() {
            Some((
                s.settings.remote_server_url.clone(),
                s.settings.remote_server_url_fallback.clone(),
                s.settings.remote_shared_secret.clone(),
            ))
        } else {
            None
        };
        if let Some(acc) = s.accounts.get_mut(account_id) {
            if acc.empty_response_streak > 0 || acc.last_empty_response_at.is_some() {
                acc.empty_response_streak = 0;
                acc.last_empty_response_at = None;
                let override_val = acc.routing_override.clone();
                changed = true;
                println!("[Proxy] 账号 {} 收到正常回复，已自动清除空响应风控标记", acc.name);
                if let Some((primary, fallback, secret)) = remote_cfg {
                    remote_sync = Some((primary, fallback, secret, account_id.to_string(), override_val));
                }
                let _ = s.save();
            }
        }
    }
    if changed {
        if let Some(app) = app_handle {
            let _ = app.emit("accounts-updated", ());
        }
    }
    if let Some((primary, fallback, secret, aid, override_val)) = remote_sync {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Ok(base) = crate::remote_client::resolve_base_url(&primary, &fallback).await {
                    let _ = crate::remote_client::report_risk_state(
                        &base,
                        &secret,
                        &aid,
                        0,
                        None,
                        override_val.as_deref(),
                    )
                    .await;
                }
            });
        }
    }
}

fn make_turn_state_ctx(
    state: &ProxyState,
    session_key: Option<&str>,
    body: &Bytes,
) -> Option<TurnStateCtx> {
    let account_id = state.store.lock().ok()?.current.clone()?;
    Some(TurnStateCtx {
        monitor: state.stats.turn_state.clone(),
        account_id,
        model: request_model(body).unwrap_or_default(),
        session_key: session_key.map(ToOwned::to_owned),
        cache_key: None,
        source: "http_response_header".to_string(),
    })
}

// ────────────────────────────────────────────────────────────────
// Bootstrap-aware streaming response：返回 Response 后在 body stream 内部
// 跑 bootstrap 嗅探 + 失败重试，期间向 client 发 SSE keep-alive 心跳。
// 这样 bootstrap 时间上限可以放宽到 30s+，不怕 client 那头超时。
// ────────────────────────────────────────────────────────────────

/// 类似 read_sse_bootstrap，但在等 chunk 期间通过 `tx` 向 client 发心跳。
async fn bootstrap_with_heartbeats(
    mut stream: ByteStream,
    byte_cap: usize,
    time_cap_ms: u64,
    tx: &tokio::sync::mpsc::Sender<Result<Bytes, reqwest::Error>>,
    heartbeat_interval: std::time::Duration,
) -> SseBootstrap {
    let mut buf = Vec::<u8>::new();
    let started = std::time::Instant::now();
    let time_cap = std::time::Duration::from_millis(time_cap_ms);
    let mut last_heartbeat = std::time::Instant::now();

    loop {
        if buf.len() >= byte_cap {
            return SseBootstrap::Ready {
                prefix: Bytes::from(buf),
                rest: stream,
            };
        }
        let elapsed = started.elapsed();
        if elapsed >= time_cap {
            return SseBootstrap::Ready {
                prefix: Bytes::from(buf),
                rest: stream,
            };
        }
        // 取 (剩余时间预算, 距下次心跳的时间) 的较小值
        let until_time_cap = time_cap - elapsed;
        let since_hb = last_heartbeat.elapsed();
        let until_hb = if since_hb >= heartbeat_interval {
            std::time::Duration::ZERO
        } else {
            heartbeat_interval - since_hb
        };
        let wait = until_time_cap.min(until_hb);

        let next = tokio::time::timeout(wait, stream.next()).await;
        match next {
            Ok(Some(Ok(chunk))) => {
                buf.extend_from_slice(&chunk);
                match classify_sse_error(&buf) {
                    SseErrorClass::PerAccountLimit => {
                        return SseBootstrap::RateLimitInStream;
                    }
                    SseErrorClass::GlobalCapacity => {
                        return SseBootstrap::CapacityInStream;
                    }
                    SseErrorClass::None => {}
                }
                if sse_buf_has_banned(&buf) {
                    return SseBootstrap::BannedInStream;
                }
                if sse_buf_has_content_event(&buf) {
                    return SseBootstrap::Ready {
                        prefix: Bytes::from(buf),
                        rest: stream,
                    };
                }
            }
            Ok(Some(Err(_))) => {
                return SseBootstrap::Ready {
                    prefix: Bytes::from(buf),
                    rest: stream,
                };
            }
            Ok(None) => {
                return SseBootstrap::Ready {
                    prefix: Bytes::from(buf),
                    rest: futures_util::stream::empty().boxed(),
                };
            }
            Err(_) => {
                // 等待超时 → 看看是不是该发心跳
                if last_heartbeat.elapsed() >= heartbeat_interval {
                    if tx
                        .send(Ok(Bytes::from_static(b": keep-alive\n\n")))
                        .await
                        .is_err()
                    {
                        // client 已断
                        return SseBootstrap::Ready {
                            prefix: Bytes::from(buf),
                            rest: stream,
                        };
                    }
                    last_heartbeat = std::time::Instant::now();
                }
            }
        }
    }
}

/// 给 body 流任务用：换号 + forward → 拿到下一个 upstream 的 raw bytes_stream。
/// 不做 bootstrap，调用方继续在新流上跑 bootstrap_with_heartbeats。
/// 用 store.current 的最新 token 在**同账号**上重发一次请求，拿新的 upstream stream。
/// 给"上游全局容量满 → 同号 backoff retry"用。不切号、不修改 store.current。
async fn acquire_same_account_upstream(
    state: &Arc<ProxyState>,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
) -> Option<ByteStream> {
    let (token, _) = get_current_token(state).await.ok()?;
    let resp = forward_with_token(state, method, upstream_url, base_headers, body, &token)
        .await
        .ok()?;
    if resp.status() != reqwest::StatusCode::OK {
        return None;
    }
    Some(resp.bytes_stream().boxed())
}

async fn acquire_replacement_upstream(
    state: &Arc<ProxyState>,
    method: &hyper::Method,
    upstream_url: &str,
    base_headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    reason: SwitchReason,
) -> Option<ByteStream> {
    let remote_arbitrates = state
        .store
        .lock()
        .map(|s| s.settings.remote_mode == "client" && !s.settings.client_owns_current)
        .unwrap_or(false);

    if remote_arbitrates {
        let remote_stream = async {
            let (current_id, primary, fallback, secret) = {
                let s = state.store.lock().ok()?;
                (
                    s.current.clone(),
                    s.settings.remote_server_url.clone(),
                    s.settings.remote_server_url_fallback.clone(),
                    s.settings.remote_shared_secret.clone(),
                )
            };
            if secret.is_empty() {
                return None;
            }
            let base = crate::remote_client::resolve_base_url(&primary, &fallback)
                .await
                .ok()?;
            let label = match &reason {
                SwitchReason::InStreamRateLimit => "in_stream_rate_limit",
                SwitchReason::InStreamBanned => "in_stream_banned",
                _ => "http_429",
            };
            let outcome = request_remote_quota_switch(&base, &secret, current_id.as_deref(), label)
                .await
                .ok()?;
            if outcome.exhausted {
                return None;
            }
            let new_current = outcome.current?;
            adopt_remote_current(state, &base, &secret, &new_current)
                .await
                .ok()?;
            let (new_token, _) = get_current_token(state).await.ok()?;
            // 切号到新账号 → prompt_cache_key 拼 account_id + 剥 x-codex-turn-state
            let body_for_new = rewrite_prompt_cache_key(body, &new_current);
            let headers_no_ts = headers_without_turn_state(base_headers);
            let resp = forward_with_token(
                state,
                method,
                upstream_url,
                &headers_no_ts,
                &body_for_new,
                &new_token,
            )
            .await
            .ok()?;
            if resp.status() != reqwest::StatusCode::OK {
                return None;
            }
            Some(resp.bytes_stream().boxed())
        }
        .await;
        if remote_stream.is_some() {
            return remote_stream;
        }
        println!("[Proxy] SSE 远端切号无果，降级本地选号兜底");
    }

    // 本地模式
    let pick = pick_next_account(state);
    let PickResult::Found { id, token } = pick else {
        return None;
    };
    do_switch(state, &id, reason).ok()?;
    // 切号到新账号 → prompt_cache_key 拼 account_id + 剥 x-codex-turn-state
    let body_for_new = rewrite_prompt_cache_key(body, &id);
    let headers_no_ts = headers_without_turn_state(base_headers);
    let resp = forward_with_token(
        state,
        method,
        upstream_url,
        &headers_no_ts,
        &body_for_new,
        &token,
    )
    .await
    .ok()?;
    if resp.status() != reqwest::StatusCode::OK {
        return None;
    }
    Some(resp.bytes_stream().boxed())
}

/// body stream 任务：在 channel 上跑 bootstrap → forward 全过程。
/// 期间发心跳；嗅到 RateLimit/Banned 就静默切号继续。
async fn bootstrap_loop_task(
    state: Arc<ProxyState>,
    initial_upstream: ByteStream,
    method: hyper::Method,
    upstream_url: String,
    base_headers: reqwest::header::HeaderMap,
    body: Bytes,
    affinity_ctx: Option<AffinityCtx>,
    tx: tokio::sync::mpsc::Sender<Result<Bytes, reqwest::Error>>,
) {
    let (byte_cap, time_cap_ms) = read_bootstrap_caps(&state);
    // SSE keep-alive 节奏 30s。codex 自己 idle_timeout 5 分钟（codex-rs/codex-api/src/
    // sse/responses.rs:372 + model-provider-info DEFAULT_STREAM_IDLE_TIMEOUT_MS=300_000），
    // 30s 心跳 = 5x 安全边界，比之前 1.5s 省 95% 心跳开销。
    let heartbeat = std::time::Duration::from_secs(30);
    let mut current_upstream = initial_upstream;
    let mut attempts: usize = 0;
    let mut capacity_attempts: usize = 0;
    const MAX_CAPACITY_RETRIES: usize = 3;

    loop {
        let outcome =
            bootstrap_with_heartbeats(current_upstream, byte_cap, time_cap_ms, &tx, heartbeat)
                .await;

        match outcome {
            SseBootstrap::Ready { prefix, mut rest } => {
                if !prefix.is_empty() {
                    if tx.send(Ok(prefix)).await.is_err() {
                        return;
                    }
                }
                // forward rest：client 那头本来就在听 SSE 流；上游静默时继续发 keep-alive。
                // 关键：bootstrap 只能拦 turn 起点错误。turn 跑到中段（已 commit 内容）才出
                // capacity/限额错误时，bootstrap 窗口早就过了。这里**对每个 chunk 再嗅探一次**：
                // 检到 mid-stream 错误立即**截断流不转发**给 codex（不让"Selected model is at
                // capacity"原文到达 codex），codex 看到流意外断开会自动重试这个 turn
                // (codex-rs 自己的 DEFAULT_STREAM_MAX_RETRIES=5)。比让原文显示给用户好。
                let mut tail_buf: Vec<u8> = Vec::new();
                loop {
                    match tokio::time::timeout(heartbeat, rest.next()).await {
                        Ok(Some(Ok(chunk))) => {
                            // 累计最近 2KB 用于错误事件检测（够覆盖一个完整 SSE 事件）
                            tail_buf.extend_from_slice(&chunk);
                            if tail_buf.len() > 4096 {
                                let drop_n = tail_buf.len() - 2048;
                                tail_buf.drain(..drop_n);
                            }
                            match classify_sse_error(&tail_buf) {
                                SseErrorClass::PerAccountLimit => {
                                    if current_has_luna_reserve_for_request(&state, &body) {
                                        println!("[Proxy] mid-stream Luna Reserve 可用，不切号，结束本次流让 codex 重试");
                                        return;
                                    }
                                    println!("[Proxy] mid-stream 检测到 per-account 限额，截断流不转发原文，codex 会自动 retry");
                                    mark_current_quota_depleted(&state);
                                    return; // tx drop → client 看到 stream 意外结束 → codex retry
                                }
                                SseErrorClass::GlobalCapacity => {
                                    println!("[Proxy] mid-stream 检测到 global 容量满，截断流不转发原文，codex 会自动 retry");
                                    return;
                                }
                                SseErrorClass::None => {}
                            }
                            if tx.send(Ok(chunk)).await.is_err() {
                                return;
                            }
                        }
                        Ok(Some(Err(e))) => {
                            // 上游 chunk 错误，原样透给 client（让 codex 自己处理传输错误）
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                        Ok(None) => return,
                        Err(_) => {
                            if tx
                                .send(Ok(Bytes::from_static(b": keep-alive\n\n")))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            }
            SseBootstrap::RateLimitInStream => {
                if current_has_luna_reserve_for_request(&state, &body) {
                    println!("[Proxy] SSE Luna Reserve 可用，不切号，结束本次流让 codex 重试");
                    return;
                }
                println!("[Proxy] SSE 流前缀检测到限额事件（response.failed），无损切号重发");
                mark_current_quota_depleted(&state);
                attempts += 1;
                if attempts >= MAX_429_RETRIES {
                    let _ = tx.send(Ok(Bytes::from_static(
                        b"event: response.failed\ndata: {\"error\":{\"message\":\"all accounts exhausted\",\"type\":\"usage_limit_reached\"}}\n\n",
                    ))).await;
                    return;
                }
                let new_up = match acquire_replacement_upstream(
                    &state,
                    &method,
                    &upstream_url,
                    &base_headers,
                    &body,
                    SwitchReason::InStreamRateLimit,
                )
                .await
                {
                    Some(s) => s,
                    None => {
                        let _ = tx.send(Ok(Bytes::from_static(
                            b"event: response.failed\ndata: {\"error\":{\"message\":\"switch failed\"}}\n\n",
                        ))).await;
                        return;
                    }
                };
                // 切号了 → 重新构建 affinity_ctx 用新的 current；旧的 affinity_ctx 引用的还是失败号
                let _ = &affinity_ctx; // 占位以避免 unused 警告
                current_upstream = new_up;
                continue;
            }
            SseBootstrap::CapacityInStream => {
                // 上游全局过载，不是单号问题。先同号 backoff retry，撑不住才换号兜底。
                capacity_attempts += 1;
                if capacity_attempts <= MAX_CAPACITY_RETRIES {
                    let backoff = std::time::Duration::from_secs(2 * capacity_attempts as u64);
                    println!(
                        "[Proxy] 上游容量满（全局过载），{}s 后同号 retry ({}/{})",
                        backoff.as_secs(),
                        capacity_attempts,
                        MAX_CAPACITY_RETRIES
                    );
                    tokio::time::sleep(backoff).await;
                    // 用 store.current 的最新 token 在同账号上发新请求
                    let new_up = match acquire_same_account_upstream(
                        &state,
                        &method,
                        &upstream_url,
                        &base_headers,
                        &body,
                    )
                    .await
                    {
                        Some(s) => s,
                        None => {
                            let _ = tx.send(Ok(Bytes::from_static(
                                b"event: response.failed\ndata: {\"error\":{\"message\":\"upstream capacity retry failed\"}}\n\n",
                            ))).await;
                            return;
                        }
                    };
                    current_upstream = new_up;
                    continue;
                }
                // 同号 retry 达到上限 → 兜底走切号
                println!(
                    "[Proxy] 容量满 retry 用尽 ({} 次)，降级走切号兜底",
                    MAX_CAPACITY_RETRIES
                );
                attempts += 1;
                if attempts >= MAX_429_RETRIES {
                    let _ = tx.send(Ok(Bytes::from_static(
                        b"event: response.failed\ndata: {\"error\":{\"message\":\"upstream at capacity, all retries exhausted\"}}\n\n",
                    ))).await;
                    return;
                }
                let new_up = match acquire_replacement_upstream(
                    &state,
                    &method,
                    &upstream_url,
                    &base_headers,
                    &body,
                    SwitchReason::Http429,
                )
                .await
                {
                    Some(s) => s,
                    None => {
                        let _ = tx.send(Ok(Bytes::from_static(
                            b"event: response.failed\ndata: {\"error\":{\"message\":\"switch failed after capacity\"}}\n\n",
                        ))).await;
                        return;
                    }
                };
                capacity_attempts = 0; // 切号后 capacity 计数重置
                current_upstream = new_up;
                continue;
            }
            SseBootstrap::BannedInStream => {
                println!("[Proxy] SSE 流前缀检测到封号事件，标记并无损切号重发");
                mark_current_banned(&state);
                attempts += 1;
                if attempts >= MAX_429_RETRIES {
                    let _ = tx.send(Ok(Bytes::from_static(
                        b"event: response.failed\ndata: {\"error\":{\"message\":\"all accounts banned\"}}\n\n",
                    ))).await;
                    return;
                }
                let new_up = match acquire_replacement_upstream(
                    &state,
                    &method,
                    &upstream_url,
                    &base_headers,
                    &body,
                    SwitchReason::InStreamBanned,
                )
                .await
                {
                    Some(s) => s,
                    None => {
                        let _ = tx.send(Ok(Bytes::from_static(
                            b"event: response.failed\ndata: {\"error\":{\"message\":\"switch failed\"}}\n\n",
                        ))).await;
                        return;
                    }
                };
                current_upstream = new_up;
                continue;
            }
        }
    }
}

/// 立刻返回 Response（status 200 + 上游 SSE headers），body 是后台 bootstrap+forward 任务驱动的 channel 流。
fn build_streaming_response_with_bootstrap(
    state: Arc<ProxyState>,
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    initial_upstream: ByteStream,
    method: hyper::Method,
    upstream_url: String,
    base_headers: reqwest::header::HeaderMap,
    body_bytes: Bytes,
    affinity_ctx: Option<AffinityCtx>,
    turn_state_ctx: Option<TurnStateCtx>,
) -> Response<ProxyBody> {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, reqwest::Error>>(8);

    tokio::spawn(bootstrap_loop_task(
        state.clone(),
        initial_upstream,
        method,
        upstream_url,
        base_headers,
        body_bytes,
        affinity_ctx.clone(),
        tx,
    ));

    let body_stream: ByteStream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
    .boxed();

    // 复用 build_stream_response_from_parts —— prefix 留空（已经从 task 经 tx 进了 rx），
    // 同时也能拿到 usage 提取 + affinity 记账的 end_signal。
    build_stream_response_from_parts(
        status,
        headers,
        Bytes::new(),
        body_stream,
        Some(state.tracker.clone()),
        affinity_ctx,
        turn_state_ctx,
    )
}

/// SSE 流式响应构建：复制 header + 流式传输 body + 后台提取 usage
fn build_stream_response(
    upstream_resp: reqwest::Response,
    tracker: Option<Arc<TokenTracker>>,
    affinity_ctx: Option<AffinityCtx>,
    turn_state_ctx: Option<TurnStateCtx>,
) -> Response<ProxyBody> {
    let status = upstream_resp.status();
    let headers = upstream_resp.headers().clone();
    let stream = upstream_resp.bytes_stream().boxed();
    build_stream_response_from_parts(
        status,
        headers,
        Bytes::new(),
        stream,
        tracker,
        affinity_ctx,
        turn_state_ctx,
    )
}

// ────────────────────────────────────────────────────────────────
// SSE 审查事件嗅探（采样阶段）
// 目标：上游 SSE 里出现 OpenAI 内容审查信号（cybersecurity flag /
// content_policy_violation / refusal / content_filter）时，把整段
// SSE 体落盘到独立样本文件，便于后续写精准过滤。每条流第一次命中
// 即 dump，避免巨流多次写盘；采样阶段不修改流本身。
// ────────────────────────────────────────────────────────────────

const MODERATION_SNIFF_KEYWORDS: &[&str] = &[
    "flagged for possible cybersecurity",
    "chatgpt.com/cyber",
    "trusted access for cyber",
    "content_policy_violation",
    "content_filter",
    "\"refusal\"",
    "response.refusal",
    "incomplete_details",
];

fn moderation_sniff_hit(window_lower: &str) -> Option<&'static str> {
    MODERATION_SNIFF_KEYWORDS
        .iter()
        .copied()
        .find(|kw| window_lower.contains(kw))
}

fn dump_moderation_sample(buf: Arc<Mutex<Vec<u8>>>, hit_kw: &'static str) {
    tokio::spawn(async move {
        let snapshot = match buf.lock() {
            Ok(b) => b.clone(),
            Err(_) => return,
        };
        let Some(home) = dirs::home_dir() else { return };
        let dir = home.join(".codex-switcher").join("moderation-samples");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("[Proxy] moderation 样本目录创建失败: {}", e);
            return;
        }
        let ts = chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ").to_string();
        let path = dir.join(format!("sample-{}.log", ts));
        let header = format!(
            "# moderation sniff hit: {}\n# captured_at: {}\n# bytes: {}\n# ───────────────────────────────────────────\n",
            hit_kw,
            chrono::Utc::now().to_rfc3339(),
            snapshot.len()
        );
        let mut payload = Vec::with_capacity(header.len() + snapshot.len());
        payload.extend_from_slice(header.as_bytes());
        payload.extend_from_slice(&snapshot);
        if let Err(e) = std::fs::write(&path, &payload) {
            eprintln!("[Proxy] moderation 样本写盘失败: {}", e);
            return;
        }
        println!(
            "[Proxy] 命中审查关键词「{}」→ 样本已落盘: {}",
            hit_kw,
            path.display()
        );
    });
}

async fn buffer_upstream_response(
    response: reqwest::Response,
) -> Result<(reqwest::header::HeaderMap, Bytes), Response<ProxyBody>> {
    let headers = response.headers().clone();
    response
        .bytes()
        .await
        .map(|body| (headers, body))
        .map_err(|error| {
            error_response(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "Upstream response body was interrupted: {}",
                    error.without_url()
                ),
            )
        })
}

/// Copy response metadata without forwarding stale framing or account identity.
fn response_builder_with_upstream_headers(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> hyper::http::response::Builder {
    let mut builder = Response::builder().status(status.as_u16());

    for (name, value) in headers {
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "connection" | "trailer" | "upgrade"
        ) || is_private_upstream_response_header(name.as_str())
        {
            continue;
        }
        if let Ok(hn) = HeaderName::from_bytes(name.as_str().as_bytes()) {
            if let Ok(hv) = HeaderValue::from_bytes(value.as_bytes()) {
                builder = builder.header(hn, hv);
            }
        }
    }

    builder
}

/// 同上，但允许传入已经缓冲的 prefix（bootstrap 阶段读到的字节），prefix 先发再接 rest。
fn build_stream_response_from_parts(
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    prefix: Bytes,
    rest: ByteStream,
    tracker: Option<Arc<TokenTracker>>,
    affinity_ctx: Option<AffinityCtx>,
    turn_state_ctx: Option<TurnStateCtx>,
) -> Response<ProxyBody> {
    let builder = response_builder_with_upstream_headers(status, &headers);

    let usage_buf = Arc::new(Mutex::new(Vec::<u8>::new()));

    if let (Some(ctx), Some(aff)) = (&turn_state_ctx, &affinity_ctx) {
        if status == reqwest::StatusCode::OK {
            crate::model_integrity::observe(
                &aff.store,
                aff.app_handle.as_ref(),
                &aff.account_id,
                &ctx.model,
                headers.contains_key(crate::model_integrity::MARKER),
            );
        }
    }
    if let Some(ctx) = &turn_state_ctx {
        if let Some(value) = headers
            .get("x-codex-turn-state")
            .and_then(|value| value.to_str().ok())
        {
            ctx.monitor.observe(
                value,
                Some(&ctx.account_id),
                Some(&ctx.model),
                ctx.session_key.as_deref(),
                &ctx.source,
                status.as_u16(),
            );
            if let Some(cache_key) = ctx.cache_key.as_deref() {
                ctx.monitor.remember(cache_key, &ctx.account_id, value);
            }
        }
    }
    if !prefix.is_empty() {
        if let Ok(mut b) = usage_buf.lock() {
            b.extend_from_slice(&prefix);
        }
    }
    let buf_clone = usage_buf.clone();
    let tracker_clone = tracker.clone();
    // 仅 200 + SSE 才嗅探审查事件；注意 OpenAI `/backend-api/codex/responses` 实测常返回
    // `HTTP 200` + `transfer-encoding: chunked` 但**缺失 `Content-Type` 头**，
    // 因此 `sse_error_sniff_enabled` 只要 status == 200 且非二进制媒体类型就启用，
    // 否则 `is_sse_server_overloaded` / `is_silent_empty_sse_response` 会全部被跳过！
    let content_type_lower = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase());
    let moderation_sniff_enabled = status == reqwest::StatusCode::OK
        && content_type_lower
            .as_deref()
            .map(|v| v.contains("event-stream"))
            .unwrap_or(false);
    let sse_error_sniff_enabled = status == reqwest::StatusCode::OK
        && !content_type_lower
            .as_deref()
            .map(|v| {
                v.starts_with("image/")
                    || v.starts_with("audio/")
                    || v.starts_with("video/")
                    || v.contains("octet-stream")
            })
            .unwrap_or(false);
    let moderation_dumped = Arc::new(AtomicBool::new(false));
    let moderation_dumped_clone = moderation_dumped.clone();
    let moderation_buf_clone = usage_buf.clone();
    let overloaded_handled = Arc::new(AtomicBool::new(false));
    let overloaded_handled_chunk = overloaded_handled.clone();
    let overloaded_handled_end = overloaded_handled.clone();
    let saw_output = Arc::new(AtomicBool::new(false));
    let saw_output_chunk = saw_output.clone();
    let affinity_chunk = affinity_ctx.clone();
    // 命中后如果 prefix 里就有关键词，开流瞬间就 dump 一次（不等首个 chunk）
    if (moderation_sniff_enabled || sse_error_sniff_enabled) && !prefix.is_empty() {
        let prefix_lossy = String::from_utf8_lossy(&prefix);
        if prefix_lossy.contains("response.completed") || prefix_lossy.contains("response.output_text.delta") {
            saw_output.store(true, Ordering::Relaxed);
        }
        if moderation_sniff_enabled {
            let prefix_lower = prefix_lossy.to_lowercase();
            if let Some(kw) = moderation_sniff_hit(&prefix_lower) {
                if !moderation_dumped.swap(true, Ordering::Relaxed) {
                    dump_moderation_sample(usage_buf.clone(), kw);
                }
            }
        }
        if sse_error_sniff_enabled
            && !saw_output.load(Ordering::Relaxed)
            && is_sse_server_overloaded(&prefix)
            && !overloaded_handled.swap(true, Ordering::Relaxed)
        {
            if let Some(ctx) = &affinity_ctx {
                if let Some(ps) = &ctx.proxy_state {
                    handle_server_overloaded_account(ps, &ctx.account_id);
                } else {
                    record_text_risk_signal(
                        &ctx.store,
                        ctx.app_handle.as_ref(),
                        &ctx.account_id,
                        RiskSignalKind::ServerOverloaded,
                    );
                }
            }
        }
    }

    // 把 prefix 当作流的第一个 chunk 先吐出去（空 prefix 时跳过）
    let prefix_stream: ByteStream = if prefix.is_empty() {
        futures_util::stream::empty().boxed()
    } else {
        futures_util::stream::once(async move { Ok(prefix) }).boxed()
    };
    // 仅 SSE 响应才套 keep-alive heartbeat。非 SSE（如 /compact 返回的 JSON）注入
    // `: keep-alive\n\n` 会把额外字节塞进 JSON body，导致 codex 解析失败。
    // `control character (U+0000-U+001F) found while parsing a string` 直接挂掉。
    let is_sse = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase().contains("event-stream"))
        .unwrap_or(false);
    let upstream_stream: ByteStream = prefix_stream.chain(rest).boxed();
    let raw_stream: ByteStream = if is_sse {
        wrap_with_sse_watchdog(
            upstream_stream,
            affinity_ctx
                .as_ref()
                .map(|ctx| SseStreamDiagnostic {
                    session_key: ctx.session_key.clone().unwrap_or_default(),
                    initial_account_id: ctx.account_id.clone(),
                })
                .unwrap_or_default(),
        )
    } else {
        upstream_stream
    };

    let stream = raw_stream.map(move |result| match result {
        Ok(bytes) => {
            if let Ok(mut buf) = buf_clone.lock() {
                buf.extend_from_slice(&bytes);
                // 审查嗅探：每条 SSE 流第一次命中即异步 dump 整段 buf。
                // 扫描窗口 = 新 chunk + 16KB 尾巴（防关键词跨 chunk 切断），
                // 避免对整段缓冲做 O(n²) 重扫。
                if moderation_sniff_enabled || sse_error_sniff_enabled {
                    let tail_overlap = 16 * 1024;
                    let scan_start = buf.len().saturating_sub(bytes.len() + tail_overlap);
                    let window_slice = &buf[scan_start..];
                    if moderation_sniff_enabled && !moderation_dumped_clone.load(Ordering::Relaxed) {
                        let window_lower = String::from_utf8_lossy(window_slice).to_lowercase();
                        if let Some(kw) = moderation_sniff_hit(&window_lower) {
                            if !moderation_dumped_clone.swap(true, Ordering::Relaxed) {
                                dump_moderation_sample(moderation_buf_clone.clone(), kw);
                            }
                        }
                    }
                    // 实时在 chunk 到达时检测流内过载/满载：Codex CLI 收到 event: error 后会
                    // 立刻主动断开连接，若只放在 end_signal 里会在流被 drop 时永远不执行。
                    if sse_error_sniff_enabled && !overloaded_handled_chunk.load(Ordering::Relaxed) {
                        let window_str = String::from_utf8_lossy(window_slice);
                        if window_str.contains("response.completed")
                            || window_str.contains("response.output_text.delta")
                        {
                            saw_output_chunk.store(true, Ordering::Relaxed);
                        } else if !saw_output_chunk.load(Ordering::Relaxed)
                            && is_sse_server_overloaded(window_slice)
                            && !overloaded_handled_chunk.swap(true, Ordering::Relaxed)
                        {
                            if let Some(ctx) = &affinity_chunk {
                                if let Some(ps) = &ctx.proxy_state {
                                    handle_server_overloaded_account(ps, &ctx.account_id);
                                } else {
                                    record_text_risk_signal(
                                        &ctx.store,
                                        ctx.app_handle.as_ref(),
                                        &ctx.account_id,
                                        RiskSignalKind::ServerOverloaded,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Ok(Frame::data(bytes))
        }
        Err(e) => Err(e.to_string()),
    });

    let buf_for_end = usage_buf;
    let affinity_clone = affinity_ctx.clone();
    let end_signal = futures_util::stream::once(async move {
        if let Ok(buf) = buf_for_end.lock() {
            if !buf.is_empty() {
                if let Some(mut usage) = crate::token_tracker::extract_usage_from_sse(&buf, "") {
                    let cache_pct = if usage.input_tokens > 0 {
                        (usage.cached_input_tokens as f64 / usage.input_tokens as f64) * 100.0
                    } else {
                        0.0
                    };
                    let account_id_for_record = affinity_clone
                        .as_ref()
                        .map(|c| c.account_id.clone())
                        .unwrap_or_default();
                    println!(
                        "[Proxy] Token: input={} cached={} ({:.0}%) output={} total={} model={} account={}",
                        usage.input_tokens,
                        usage.cached_input_tokens,
                        cache_pct,
                        usage.output_tokens,
                        usage.total_tokens,
                        usage.model,
                        if account_id_for_record.is_empty() { "?" } else { &account_id_for_record }
                    );
                    if let Some(ctx) = &affinity_clone {
                        if usage.output_tokens > 0 {
                            clear_text_empty_response(&ctx.store, ctx.app_handle.as_ref(), &ctx.account_id);
                        }
                        if let Some(sk) = ctx.session_key.as_deref() {
                            ctx.affinity.record_cache_hit(
                                sk,
                                &ctx.account_id,
                                usage.cached_input_tokens,
                            );
                        }
                    }
                    let session_key_for_record = affinity_clone
                        .as_ref()
                        .and_then(|c| c.session_key.clone())
                        .unwrap_or_default();
                    usage.account_id = account_id_for_record;
                    usage.session_key = session_key_for_record;
                    if let Some(tracker) = tracker_clone {
                        tracker.record(usage);
                    }
                } else if sse_error_sniff_enabled && is_silent_empty_sse_response(&buf) {
                    if let Some(ctx) = &affinity_clone {
                        if record_text_risk_signal(&ctx.store, ctx.app_handle.as_ref(), &ctx.account_id, RiskSignalKind::SilentEmpty) {
                            if let Some(ps) = &ctx.proxy_state {
                                switch_away_from_risk_account(ps, &ctx.account_id);
                            }
                        }
                    }
                } else if sse_error_sniff_enabled
                    && !overloaded_handled_end.load(Ordering::Relaxed)
                    && is_sse_server_overloaded(&buf)
                    && !overloaded_handled_end.swap(true, Ordering::Relaxed)
                {
                    if let Some(ctx) = &affinity_clone {
                        if let Some(ps) = &ctx.proxy_state {
                            handle_server_overloaded_account(ps, &ctx.account_id);
                        } else {
                            record_text_risk_signal(&ctx.store, ctx.app_handle.as_ref(), &ctx.account_id, RiskSignalKind::ServerOverloaded);
                        }
                    }
                }
            }
        }
        Err("".to_string())
    })
    .filter(|_| futures_util::future::ready(false));

    let combined = stream.chain(end_signal);

    builder
        .body(BodyExt::boxed_unsync(StreamBody::new(combined)))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "流构建失败"))
}

/// Full body 包装（用于错误响应等小数据）
fn full_body(bytes: Bytes) -> ProxyBody {
    Full::new(bytes).map_err(|_| String::new()).boxed_unsync()
}

// ────────────────────────────────────────────────────────────────
// WebSocket 代理
// ────────────────────────────────────────────────────────────────

// Limit the local frame even when Codex replays a large history. Leave the
// upstream decoder and tungstenite's total message limit unchanged.
fn client_ws_config() -> tungstenite::protocol::WebSocketConfig {
    tungstenite::protocol::WebSocketConfig::default().max_frame_size(Some(32 * 1024 * 1024))
}

// A slow multi-MiB upload can block a queued automatic Pong behind the whole
// data frame. Keep one logical message but allow control frames between chunks.
const WS_UPLOAD_CHUNK: usize = 16 * 1024;

async fn send_ws_upload<S>(
    writer: &mut S,
    message: tungstenite::Message,
) -> Result<(), tungstenite::Error>
where
    S: futures_util::Sink<tungstenite::Message, Error = tungstenite::Error> + Unpin,
{
    use tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame,
    };
    use tungstenite::Message;

    if message.len() <= WS_UPLOAD_CHUNK {
        return writer.send(message).await;
    }
    let mut opcode = match &message {
        Message::Text(_) => Data::Text,
        Message::Binary(_) => Data::Binary,
        _ => return writer.send(message).await,
    };
    let mut data = message.into_data();
    while !data.is_empty() {
        let chunk = data.split_to(data.len().min(WS_UPLOAD_CHUNK));
        let frame = Frame::message(chunk, OpCode::Data(opcode), data.is_empty());
        writer.send(Message::Frame(frame)).await?;
        opcode = Data::Continue;
    }
    Ok(())
}

// 重发过载请求时，处理响应的任务本身也会等待写入。保持读取，
// 让 tungstenite 及时自动回复 Ping。通道有界，慢客户端仍会施加背压。
async fn read_ws_upstream<S>(
    mut reader: S,
    tx: tokio::sync::mpsc::Sender<Result<tungstenite::Message, tungstenite::Error>>,
) where
    S: futures_util::Stream<Item = Result<tungstenite::Message, tungstenite::Error>> + Unpin,
{
    while let Some(msg) = reader.next().await {
        if matches!(&msg, Ok(message) if message.is_ping()) {
            continue;
        }
        let terminal = msg.as_ref().map_or(true, |message| message.is_close());
        if tx.send(msg).await.is_err() || terminal {
            break;
        }
    }
}

async fn close_failed_bridge<S>(client: &mut S, oversized: bool)
where
    S: futures_util::Sink<tungstenite::Message, Error = tungstenite::Error> + Unpin,
{
    use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    let (code, reason) = if oversized {
        (CloseCode::Size, "Request exceeds WebSocket size limit")
    } else {
        (CloseCode::Error, "Upstream connection interrupted")
    };
    let close = tungstenite::Message::Close(Some(CloseFrame { code, reason: reason.into() }));
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), client.send(close)).await;
}

/// 检测是否为 WebSocket 升级请求
fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    req.headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_lowercase().contains("websocket"))
        .unwrap_or(false)
}

/// 处理 WebSocket 代理：连接上游 + 双向桥接
async fn handle_websocket(
    state: Arc<ProxyState>,
    mut req: Request<Incoming>,
) -> Result<Response<ProxyBody>, Infallible> {
    if let Some(resp) = text_pool_all_disabled_response(&state) {
        return Ok(resp);
    }
    let reserve_requested = routing_hint_model(req.headers()).as_deref().is_some_and(|model| {
        model.eq_ignore_ascii_case("gpt-reserve") || model.eq_ignore_ascii_case("gpt-5.6-luna")
    });
    if !reserve_requested { activate_priority_subscription(&state); }
    if !(reserve_requested && current_has_luna_reserve(&state)) {
        switch_credits_to_subscription(&state);
    }
    // 1. 获取 token 和上游地址
    let (mut token, mut is_chatgpt) = match get_current_token(&state).await {
        Ok(t) => t,
        Err(e) => return Ok(error_response(StatusCode::SERVICE_UNAVAILABLE, &e)),
    };

    // Codex Desktop sends the model routing hint on the upgrade request, before
    // the first response.create frame arrives. Use it so Luna Reserve can skip
    // the ordinary-quota precheck switch instead of being moved to another account.
    let luna_reserve_requested =
        routing_hint_model(req.headers())
            .as_deref()
            .is_some_and(|model| {
                model.eq_ignore_ascii_case("gpt-reserve")
                    || model.eq_ignore_ascii_case("gpt-5.6-luna")
            });

    // 预检：如果当前账号没额度，先切号再连接
    {
        let should_switch = {
            let store = match state.store.lock() {
                Ok(s) => s,
                Err(_) => return Ok(error_response(StatusCode::INTERNAL_SERVER_ERROR, "锁失败")),
            };
            if let Some(current_id) = &store.current {
                store
                    .accounts
                    .get(current_id)
                    .and_then(|a| {
                        // current 是 Relay 时按设置决定是否预检切走
                        if a.is_relay() && !store.settings.relay_auto_switch_out {
                            return Some(false);
                        }
                        if a.is_banned || a.is_token_invalid || a.is_logged_out {
                            return Some(true);
                        }
                        a.cached_quota.as_ref().map(|q| !q.has_usable_quota())
                    })
                    .unwrap_or(false)
            } else {
                false
            }
        };

        if should_switch && !(luna_reserve_requested && current_has_luna_reserve(&state)) {
            println!("[Proxy] WebSocket 预检：当前账号无额度，尝试切号...");
            // 最多尝试 3 个候选号，查 API 确认有额度才切
            for _attempt in 0..3 {
                if let PickResult::Found {
                    id,
                    token: new_token,
                } = pick_next_account(&state)
                {
                    // 查 API 确认候选号是否真的有额度
                    let has_quota = {
                        let (at, aid, rt) = {
                            let store = state.store.lock().map_err(|e| e.to_string()).ok();
                            if let Some(s) = store {
                                let acc = s.accounts.get(&id);
                                acc.map(|a| {
                                    (
                                        AccountStore::extract_access_token(&a.auth_json),
                                        AccountStore::extract_account_id(&a.auth_json),
                                        a.refresh_token.clone(),
                                    )
                                })
                                .unwrap_or((None, None, None))
                            } else {
                                (None, None, None)
                            }
                        };
                        if let Some(access_token) = at {
                            match crate::usage::UsageFetcher::fetch_usage_direct(
                                access_token,
                                aid,
                                rt,
                                false,
                                Some(id.to_string()),
                            )
                            .await
                            {
                                Ok((usage, _)) => {
                                    // 写 quota 快照
                                    let email_snap = state
                                        .store
                                        .lock()
                                        .ok()
                                        .and_then(|s| {
                                            s.accounts.get(&id).and_then(|a| {
                                                crate::account::AccountStore::extract_email(
                                                    &a.auth_json,
                                                )
                                            })
                                        })
                                        .unwrap_or_default();
                                    crate::quota_snapshot::append_from_usage(
                                        &id,
                                        &email_snap,
                                        &usage,
                                        "ws_precheck",
                                    );
                                    // 更新缓存
                                    if let Ok(mut store) = state.store.lock() {
                                        if let Some(acc) = store.accounts.get_mut(&id) {
                                            acc.cached_quota = Some(crate::account::CachedQuota {
                                                desktop_gate: usage.desktop_gate.clone(),
                                                five_hour_left: usage.five_hour_left as f64,
                                                five_hour_reset: usage.five_hour_reset.clone(),
                                                five_hour_reset_at: usage.five_hour_reset_at,
                                                primary_window_seconds: usage
                                                    .primary_window_seconds,
                                                five_hour_label: usage.five_hour_label.clone(),
                                                weekly_left: usage.weekly_left as f64,
                                                weekly_reset: usage.weekly_reset.clone(),
                                                weekly_reset_at: usage.weekly_reset_at,
                                                secondary_window_seconds: usage
                                                    .secondary_window_seconds,
                                                weekly_label: usage.weekly_label.clone(),
                                                plan_type: usage.plan_type.clone(),
                                                is_valid_for_cli: usage.is_valid_for_cli,
                                                credits_balance: usage.credits_balance,
                                                has_credits: usage.has_credits,
                                                reset_credits: usage.reset_credits,
                                                spark: usage.spark.clone(),
                                                luna_reserve: usage.luna_reserve.clone(),
                                                updated_at: chrono::Utc::now(),
                                            });
                                            let _ = store.save();
                                        }
                                    }
                                    usage.has_usable_quota()
                                }
                                Err(e) => {
                                    println!("[Proxy] 预检查询候选号额度失败: {}", e);
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    };

                    if has_quota {
                        if do_switch(&state, &id, SwitchReason::WebSocketPrecheck).is_ok() {
                            is_chatgpt = new_token.starts_with("eyJ");
                            token = new_token;
                            println!("[Proxy] WebSocket 预检切号成功（已确认有额度）");
                        }
                        break;
                    } else {
                        println!("[Proxy] 候选号无额度，跳过继续找...");
                        // 标记为耗尽，下次不再选
                        mark_account_quota_depleted(&state, &id);
                    }
                } else {
                    println!("[Proxy] 无可用候选号");
                    break;
                }
            }
        }
    }

    let mut socket_account_id = egress_account_id_for_token(&state, &token);
    if is_chatgpt {
        if let Some((id, spread_token)) = ws_spread_account(&state, req.headers()) {
            if socket_account_id.as_deref() != Some(id.as_str()) {
                println!("[Proxy] WS session → {}", id);
                token = spread_token;
                socket_account_id = Some(id);
            }
        }
    }

    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let relay_account_id = state.store.lock().ok().and_then(|s| {
        s.current
            .clone()
            .or_else(|| crate::relay_catalog::relay_only_account_id(&s))
    });
    let relay_base_url = relay_account_id
        .as_deref()
        .and_then(|id| account_relay_base_url(&state, id));
    let (http_url, _upstream_host) = get_upstream(is_chatgpt, relay_base_url.as_deref(), &path);

    // http(s):// → ws(s)://
    let ws_url = http_url
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    println!("[Proxy] → upstream WS: {}", ws_url);

    // 2. 构建上游 WebSocket 请求（透明 header 转发 + token 注入）
    let mut upstream_req: tungstenite::http::Request<()> =
        match ws_url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                return Ok(error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("WebSocket 请求构建失败: {}", e),
                ))
            }
        };

    // 转发客户端 header（排除 WebSocket 握手专用 header，由 into_client_request 生成）
    for (name, value) in req.headers() {
        let lower = name.as_str().to_lowercase();
        if matches!(
            lower.as_str(),
            "authorization"
                | CHATGPT_ACCOUNT_ID_HEADER
                | "host"
                | "upgrade"
                | "connection"
                | "sec-websocket-key"
                | "sec-websocket-version"
                | "sec-websocket-extensions"
                | "cookie"
                | "session_id"
                | "x-worker-id"
                | "x-task-id"
                | WORKER_ROUTE_HEADER
                | WORKER_FOLLOW_CURRENT_HEADER
                | "x-pi-agent-sdk"
                | "traceparent"
                | "tracestate"
                | "baggage"
                | "x-forwarded-for"
                | "x-real-ip"
                | "forwarded"
                | "via"
        ) || lower.starts_with("x-stainless-")
        {
            continue;
        }
        upstream_req
            .headers_mut()
            .insert(name.clone(), value.clone());
    }

    // 注入本次实际选择账号的 token + workspace account id（不可沿用 Desktop 入站值）
    let chatgpt_account_id = chatgpt_account_id_for_token(&state, &token);
    bind_websocket_upstream_identity(
        upstream_req.headers_mut(),
        &token,
        chatgpt_account_id.as_deref(),
    );
    apply_ws_routing_override(&state, &token, upstream_req.headers_mut());
    unify_client_identity_headers(
        upstream_req.headers_mut(),
        &client_identity_for_account(&state, socket_account_id.as_deref()),
    );

    // 3. 连接上游 WebSocket（认证失败时自动切号重连）
    let connect_result = connect_ws_for_account(&state, socket_account_id.as_deref(), upstream_req).await;

    let (upstream_ws, upstream_handshake_resp) = match connect_result {
        Ok(conn) => conn,
        Err(e) => {
            crate::concurrency::log_note("ws_handshake_error", serde_json::json!({
                "account": socket_account_id,
                "error": e.to_string().chars().take(300).collect::<String>(),
            }));
            let err_lower = e.to_string().to_lowercase();
            let is_auth_err = err_lower.contains("401")
                || err_lower.contains("403")
                || err_lower.contains("unauthorized")
                || err_lower.contains("forbidden");
            // 切号策略（与 OpenAI 风控对齐）：**只有上游明确给出 per-account 额度信号
            // （429 / usage_limit_reached / insufficient_quota 等）才允许切号**。
            //   - global 容量满（503 / at capacity / overloaded）→ 同号 backoff retry，不切号
            //   - 401/403 auth → 原地 silent_refresh 当前账号，不切号
            //   - 纯网络层 / 502 / 504 / 未知 → 直接返回错误让 codex 自己重连，不切号
            // 频繁切号 = 频繁改写 ~/.codex/auth.json / 轮换身份，会被 OpenAI 判异常封号；
            // 而把网络抖动当成"额度耗尽"切号，还会把整个号池误标 five_hour_left=0。
            let is_global_capacity =
                err_lower.contains("503") || matches_global_capacity(&err_lower);
            let is_per_account_limit = err_lower.contains("429")
                || PER_ACCOUNT_LIMIT_KEYWORDS
                    .iter()
                    .any(|kw| err_lower.contains(kw));

            // 复用：用给定 token / 协议 / relay base 构建上游 WS 请求（透明 header + 注入 Bearer）
            let make_upstream_req = |tok: &str,
                                     chatgpt: bool,
                                     relay: Option<&str>|
             -> Option<tungstenite::http::Request<()>> {
                let (h_url, _) = get_upstream(chatgpt, relay, &path);
                let w_url = h_url
                    .replacen("https://", "wss://", 1)
                    .replacen("http://", "ws://", 1);
                let mut r = w_url.as_str().into_client_request().ok()?;
                for (name, value) in req.headers() {
                    let lower = name.as_str().to_lowercase();
                    if matches!(
                        lower.as_str(),
                        "authorization"
                            | CHATGPT_ACCOUNT_ID_HEADER
                            | "host"
                            | "upgrade"
                            | "connection"
                            | "sec-websocket-key"
                            | "sec-websocket-version"
                            | "sec-websocket-extensions"
                            | "cookie"
                            | "session_id"
                            | "x-worker-id"
                            | "x-task-id"
                            | WORKER_ROUTE_HEADER
                            | WORKER_FOLLOW_CURRENT_HEADER
                            | "x-pi-agent-sdk"
                            | "traceparent"
                            | "tracestate"
                            | "baggage"
                            | "x-forwarded-for"
                            | "x-real-ip"
                            | "forwarded"
                            | "via"
                    ) || lower.starts_with("x-stainless-")
                    {
                        continue;
                    }
                    r.headers_mut().insert(name.clone(), value.clone());
                }
                let chatgpt_account_id = chatgpt_account_id_for_token(&state, tok);
                bind_websocket_upstream_identity(
                    r.headers_mut(),
                    tok,
                    chatgpt_account_id.as_deref(),
                );
                apply_ws_routing_override(&state, tok, r.headers_mut());
                let tok_aid = egress_account_id_for_token(&state, tok);
                unify_client_identity_headers(
                    r.headers_mut(),
                    &client_identity_for_account(&state, tok_aid.as_deref()),
                );
                Some(r)
            };

            // ───── 1) 全局容量满 → 同号 backoff retry，绝不切号 ─────
            if is_global_capacity && !is_per_account_limit {
                println!("[Proxy] WebSocket 握手被上游拒绝（容量满），同号 backoff retry...");
                let mut same_account_retry = None;
                for attempt in 1..=3u64 {
                    let backoff = std::time::Duration::from_secs(2 * attempt);
                    tokio::time::sleep(backoff).await;
                    let cur_token = match get_current_token(&state).await {
                        Ok((t, _)) => t,
                        Err(_) => continue,
                    };
                    let cur_chatgpt = cur_token.starts_with("eyJ");
                    let cur_relay = state
                        .store
                        .lock()
                        .ok()
                        .and_then(|s| s.current.clone())
                        .and_then(|id| account_relay_base_url(&state, &id));
                    let (cur_url, _) = get_upstream(cur_chatgpt, cur_relay.as_deref(), &path);
                    let ws = cur_url
                        .replacen("https://", "wss://", 1)
                        .replacen("http://", "ws://", 1);
                    if let Ok(mut r) = ws.as_str().into_client_request() {
                        for (n, v) in req.headers() {
                            let l = n.as_str().to_lowercase();
                            if matches!(
                                l.as_str(),
                                "authorization"
                                    | CHATGPT_ACCOUNT_ID_HEADER
                                    | "host"
                                    | "upgrade"
                                    | "connection"
                                    | "sec-websocket-key"
                                    | "sec-websocket-version"
                                    | "sec-websocket-extensions"
                            ) {
                                continue;
                            }
                            r.headers_mut().insert(n.clone(), v.clone());
                        }
                        let chatgpt_account_id = chatgpt_account_id_for_token(&state, &cur_token);
                        bind_websocket_upstream_identity(
                            r.headers_mut(),
                            &cur_token,
                            chatgpt_account_id.as_deref(),
                        );
                        apply_ws_routing_override(&state, &cur_token, r.headers_mut());
                        let cur_aid = egress_account_id_for_token(&state, &cur_token);
                        unify_client_identity_headers(
                            r.headers_mut(),
                            &client_identity_for_account(&state, cur_aid.as_deref()),
                        );
                        if let Ok(c) = connect_ws_for_account(&state, cur_aid.as_deref(), r).await {
                            println!("[Proxy] 容量满同号 retry 第 {} 次成功", attempt);
                            crate::concurrency::log_note("ws_handshake_retry", serde_json::json!({"result": "same_account_ok", "attempt": attempt}));
                            socket_account_id = cur_aid;
                            same_account_retry = Some(c);
                            break;
                        }
                    }
                }
                if let Some(conn) = same_account_retry {
                    conn
                } else {
                    // 容量满是上游全局问题，切号也撞同样错且烧账号 → 不切号，直接报错让 codex 重连
                    println!("[Proxy] 容量满同号 retry 三次都失败，不切号，返回错误");
                    crate::concurrency::log_note("ws_handshake_retry", serde_json::json!({"result": "same_account_failed", "attempts": 3}));
                    return Ok(error_response(
                        StatusCode::BAD_GATEWAY,
                        "上游容量满，已同号重试无果",
                    ));
                }
            } else if is_per_account_limit {
                // ───── 2) 明确 per-account 限额 → 切号（唯一允许切号的情况）─────
                println!("[Proxy] WebSocket 握手命中 per-account 限额，标记当前号耗尽并切号...");
                if let Some(id) = socket_account_id.as_deref() {
                    mark_account_quota_depleted(&state, id);
                }

                // 最多试 3 个号。注意：只有候选号自己也回 per-account 限额才标它耗尽 + 继续换；
                // 候选号若是网络层 / 其它非额度错误 → 是网络坏了不是号坏了，立刻停止，绝不标耗尽
                //（否则一波网络抖动会把整个号池误标 five_hour_left=0，连其它会话都切不动）。
                let mut retry_conn = None;
                for _attempt in 0..3 {
                    let PickResult::Found { id, token: new_tok } = pick_next_account(&state) else {
                        break;
                    };
                    if do_switch(&state, &id, SwitchReason::WebSocketPrecheck).is_err() {
                        continue;
                    }
                    let new_chatgpt = new_tok.starts_with("eyJ");
                    let new_relay = account_relay_base_url(&state, &id);
                    let Some(r) = make_upstream_req(&new_tok, new_chatgpt, new_relay.as_deref())
                    else {
                        continue;
                    };
                    match connect_ws_for_account(&state, Some(id.as_str()), r).await {
                        Ok(c) => {
                            println!("[Proxy] WebSocket 切号重连成功（{}）", id);
                            crate::concurrency::log_note("ws_handshake_retry", serde_json::json!({"result": "switched_ok", "account": id}));
                            socket_account_id = Some(id.clone());
                            retry_conn = Some(c);
                            break;
                        }
                        Err(e2) => {
                            let e2l = e2.to_string().to_lowercase();
                            let e2_is_limit = e2l.contains("429")
                                || PER_ACCOUNT_LIMIT_KEYWORDS.iter().any(|kw| e2l.contains(kw));
                            if e2_is_limit {
                                // 这个号也确实满了 → 标耗尽，换下一个
                                println!("[Proxy] 切到 {} 仍 per-account 限额，标耗尽换下一个", id);
                                crate::concurrency::log_note("ws_handshake_retry", serde_json::json!({"result": "switched_still_limited", "account": id}));
                                mark_account_quota_depleted(&state, &id);
                                continue;
                            }
                            // 网络层 / 其它非额度错误 → 不是号的问题，停止切号、不污染号池
                            println!(
                                "[Proxy] 切到 {} 后非额度错误（{}），停止切号（不标耗尽）",
                                id, e2
                            );
                            break;
                        }
                    }
                }

                match retry_conn {
                    Some(conn) => conn,
                    None => {
                        return Ok(error_response(
                            StatusCode::BAD_GATEWAY,
                            "per-account 限额切号后仍无可用账号",
                        ));
                    }
                }
            } else if is_auth_err {
                // ───── 3) auth（401/403）→ 原地刷新当前账号 token，不切号 ─────
                println!(
                    "[Proxy] WebSocket 握手 401/403，原地 silent_refresh 当前账号（不切号）..."
                );
                match silent_refresh_current(&state).await {
                    SilentRefreshOutcome::Refreshed(new_tok) => {
                        let new_chatgpt = new_tok.starts_with("eyJ");
                        let new_aid = egress_account_id_for_token(&state, &new_tok);
                        match make_upstream_req(&new_tok, new_chatgpt, relay_base_url.as_deref()) {
                            Some(r) => match connect_ws_for_account(&state, new_aid.as_deref(), r).await {
                                Ok(c) => {
                                    socket_account_id = new_aid;
                                    c
                                },
                                Err(e2) => {
                                    return Ok(error_response(
                                        StatusCode::BAD_GATEWAY,
                                        &format!("刷新后 WebSocket 仍连接失败: {}", e2),
                                    ));
                                }
                            },
                            None => {
                                return Ok(error_response(
                                    StatusCode::BAD_GATEWAY,
                                    "刷新后 WebSocket 请求构建失败",
                                ));
                            }
                        }
                    }
                    _ => {
                        // LoggedOut / NoRefreshToken / OtherError：不在 WS 路径切号（避免烧号），
                        // 报错让 codex 自己重连；真要换号交给用户或 HTTP 路径决策
                        return Ok(error_response(
                            StatusCode::BAD_GATEWAY,
                            "WebSocket 认证失败（已尝试刷新当前账号，未切号）",
                        ));
                    }
                }
            } else {
                // ───── 4) 纯网络层 / 502 / 504 / 未知 → 不切号，直接返回让 codex 重连 ─────
                eprintln!(
                    "[Proxy] WebSocket 上游连接失败（网络层/非额度，不切号）: {}",
                    e
                );
                return Ok(error_response(
                    StatusCode::BAD_GATEWAY,
                    "WebSocket 上游连接失败",
                ));
            }
        }
    };

    println!("[Proxy] WebSocket 上游已连接");

    // WebSocket messages do not carry HTTP response headers, but the upstream
    // handshake can. Observe that header if present; do not inspect or mutate
    // any WebSocket payload for turn-state.
    if let Some(value) = upstream_handshake_resp
        .headers()
        .get("x-codex-turn-state")
        .and_then(|value| value.to_str().ok())
    {
        let ws_account_id = socket_account_id.clone();
        let ws_model = routing_hint_model(req.headers());
        let ws_session = crate::session_affinity::extract_session_key(&[], req.headers());
        state.stats.turn_state.observe(
            value,
            ws_account_id.as_deref(),
            ws_model.as_deref(),
            ws_session.as_deref(),
            "websocket_handshake",
            101,
        );
    }

    // 4. 计算 Sec-WebSocket-Accept 回复客户端
    let ws_key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let accept_key = tungstenite::handshake::derive_accept_key(ws_key.as_bytes());

    // 5. 提取 hyper upgrade handle（必须在返回 101 之前）
    let preview_thread = tool_previews::thread_id(req.headers());
    let on_upgrade = hyper::upgrade::on(&mut req);

    // 6. 构建 101 响应，转发上游的响应 header（x-codex-turn-state 等）
    let mut response_builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Accept", &accept_key);

    // 转发上游响应 header（排除 WebSocket 握手 header）
    for (name, value) in upstream_handshake_resp.headers() {
        let lower = name.as_str().to_lowercase();
        if matches!(
            lower.as_str(),
            "upgrade"
                | "connection"
                | "sec-websocket-accept"
                | "sec-websocket-extensions"
                | "content-length"
                | "transfer-encoding"
        ) || is_private_upstream_response_header(&lower)
        {
            continue;
        }
        if let Ok(hn) = HeaderName::from_bytes(name.as_str().as_bytes()) {
            response_builder = response_builder.header(hn, value.clone());
        }
    }

    let response = response_builder
        .body(full_body(Bytes::new()))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "101 构建失败"));

    // 7. 后台任务：upgrade 完成后双向桥接
    let disconnect = state.ws_disconnect.clone();
    let ws_tag = crate::concurrency::current_tag().unwrap_or_default();
    let ws_account = socket_account_id.clone();
    let ws_meta = concurrency_account_meta(&state, ws_account.as_deref());
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => {
                let io = TokioIo::new(upgraded);
                let mut client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                    io,
                    tungstenite::protocol::Role::Server,
                    Some(client_ws_config()),
                )
                .await;

                println!("[Proxy] WebSocket 客户端已升级，开始桥接");

                // 检查是否有待注入的切号通知消息
                let inject_text = PENDING_INJECT_MSG.lock().ok().and_then(|mut m| m.take());
                if let Some(msg_text) = inject_text {
                    let inject_json = serde_json::json!({
                        "type": "response.output_text.delta",
                        "delta": format!("\n{}\n", msg_text)
                    });
                    let _ = futures_util::SinkExt::send(
                        &mut client_ws,
                        tungstenite::Message::Text(inject_json.to_string().into()),
                    )
                    .await;
                    println!("[Proxy] 已注入切号通知到 WebSocket");
                }

                crate::concurrency::ws_scope(
                    ws_tag,
                    "ws",
                    ws_account,
                    ws_meta,
                    bridge_websockets(client_ws, upstream_ws, disconnect, state, socket_account_id, preview_thread),
                )
                .await;
                println!("[Proxy] WebSocket 连接已关闭");
            }
            Err(e) => eprintln!("[Proxy] WebSocket upgrade 失败: {}", e),
        }
    });

    Ok(response)
}

async fn handle_model_routed_websocket(
    state: Arc<ProxyState>,
    mut req: Request<Incoming>,
) -> Result<Response<ProxyBody>, Infallible> {
    let model_hint = routing_hint_model(req.headers());
    let preview_thread = tool_previews::thread_id(req.headers());
    let key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let upgrade = hyper::upgrade::on(&mut req);
    let response = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Accept", accept)
        .body(full_body(Bytes::new()))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "101 构建失败"));
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let client = tokio_tungstenite::WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            tungstenite::protocol::Role::Server,
            Some(client_ws_config()),
        )
        .await;
        bridge_antigravity_websocket(
            client,
            std::collections::VecDeque::new(),
            state,
            model_hint,
            preview_thread,
        )
        .await;
    });
    Ok(response)
}

// ────────────────────────────────────────────────────────────────
// 错误关键词分类
// ────────────────────────────────────────────────────────────────
//
// 把信号分成两类，因为它们应该走不同的恢复策略：
//
//   PER-ACCOUNT 限额：当前号已经把自己 5h / weekly / TPM / RPM 消耗完了。
//   同号再 retry 还是同样错误。**必须切号**才能继续。
//
//   GLOBAL 容量满：OpenAI 那头模型池子过载（gpt-5-codex 一波拥堵之类）。
//   跟账号无关，所有号都会撞同一个错。同号短暂等几秒再试通常就能继续。
//   **不应该切号**，浪费账号还触发不必要的额度耗尽标记。

/// per-account 限额信号 —— 命中即切号
///
/// wire 上真实的错误码（codex-rs/codex-api/src/sse/responses.rs:543-557 +
/// api_bridge.rs:80-100）：
/// - `usage_limit_reached` — 该号 plan 配额耗尽 → CodexErr::UsageLimitReached（fatal）
/// - `insufficient_quota` — 同上 → CodexErr::QuotaExceeded（fatal）
/// - `usage_not_included` — 该号订阅不含 codex → CodexErr::UsageNotIncluded（fatal）
/// codex 都不会自己 retry，proxy 必须切号。
const PER_ACCOUNT_LIMIT_KEYWORDS: &[&str] = &[
    "usage_limit_reached", // ★ HTTP 429 / SSE response.failed 真实 code
    "usage_not_included",  // ★ 该号订阅不含 codex
    "insufficient_quota",  // ★ SSE response.failed 真实 code
    "rate_limit",
    "rate limit",
    "usage_limit",
    "usage limit",
    "too many requests",
    "billing_hard_limit",
    "tokens per min",
    "requests per min",
    "hit your usage limit",
    "upgrade to plus", // free 号耗尽时的劝升级提示
];

/// global 容量满信号 —— 命中应该同号 backoff retry，不切号
///
/// 关键：codex 二进制识别的真正错误码是 `server_is_overloaded`（注意中间的 `_is_`）和
/// `slow_down`，证据：codex-rs/codex-api/src/sse/responses.rs:566-570 +
/// api_bridge.rs:45-56。`Selected model is at capacity. Please try a different model.`
/// 是 codex 内部硬编码字符串（protocol/src/error.rs:111），不会出现在 wire data 里。
/// 所以匹配 wire 数据必须包含 server_is_overloaded / slow_down。
const GLOBAL_CAPACITY_KEYWORDS: &[&str] = &[
    "server_is_overloaded", // ★ codex 真正认的错误码
    "slow_down",            // ★ 同上
    "at capacity",
    "selected model is at capacity",
    "try a different model",
    "model_overloaded",
    "model overloaded",
    "service unavailable",
];

/// 任意限额/容量信号（任一类都算"上游不让发"）
fn matches_any_limit_signal(lower: &str) -> bool {
    PER_ACCOUNT_LIMIT_KEYWORDS
        .iter()
        .any(|kw| lower.contains(kw))
        || GLOBAL_CAPACITY_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn matches_global_capacity(lower: &str) -> bool {
    GLOBAL_CAPACITY_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

/// 老 const，保留是为了避免改太多调用点；语义保持"任何限额/容量信号"。
const RATE_LIMIT_KEYWORDS: &[&str] = &[
    // codex 二进制实际识别的错误码（codex-rs/codex-api/src/sse/responses.rs:543-570）
    "server_is_overloaded", // ★ 全局 capacity（中间有 _is_）
    "slow_down",            // ★ 全局 capacity
    "usage_limit_reached",  // ★ per-account 配额耗尽
    "usage_not_included",   // ★ 该号订阅不含 codex
    "insufficient_quota",   // ★ per-account 配额
    "rate_limit",
    "rate limit",
    "usage_limit",
    "usage limit",
    "too many requests",
    "billing_hard_limit",
    "tokens per min",
    "requests per min",
    "at capacity",
    "selected model is at capacity",
    "try a different model",
    "model_overloaded",
    "model overloaded",
    "service unavailable",
    "hit your usage limit",
    "upgrade to plus",
];

fn detect_ws_rate_limit(msg: &tungstenite::Message) -> bool {
    if let tungstenite::Message::Text(ref text) = msg {
        let lower = text.to_lowercase();

        // 快速文本匹配
        let matched = RATE_LIMIT_KEYWORDS.iter().any(|kw| lower.contains(kw));
        if !matched {
            return false;
        }

        if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
            let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

            // response.failed / error 类型：必须看内层 error.code / error.type，
            // 不能假设所有 response.failed 都是限额。上游因 model_error /
            // content_policy / invalid_request_error / 等非限额原因也会发
            // response.failed，盲目切号会浪费账号 + 让 codex 看到「ws closed
            // before response.completed」+ Reconnecting。
            if msg_type == "response.failed" || msg_type == "error" {
                let error_obj = val
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| val.get("error"));
                let inner_code = error_obj
                    .and_then(|e| e.get("code").or_else(|| e.get("type")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let inner_msg = error_obj
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");

                // 已知的限额 / 容量 code（is_capacity_only 后面再细分全局 vs 单号）
                const RATE_LIMIT_CODES: &[&str] = &[
                    "usage_limit_reached",
                    "rate_limit_exceeded",
                    "rate_limit_error",
                    "insufficient_quota",
                    "billing_hard_limit_reached",
                    "server_is_overloaded",
                    "model_overloaded",
                    "slow_down",
                ];

                let code_match = RATE_LIMIT_CODES
                    .iter()
                    .any(|c| inner_code.eq_ignore_ascii_case(c));
                let inner_msg_lower = inner_msg.to_lowercase();
                let msg_match = inner_msg_lower.contains("usage limit")
                    || inner_msg_lower.contains("rate limit")
                    || inner_msg_lower.contains("too many requests")
                    || inner_msg_lower.contains("hit your usage limit");

                if code_match || msg_match {
                    println!("[Proxy] WS 限额: type={} code={}", msg_type, inner_code);
                    return true;
                }

                // 非限额错误（model_error / invalid_request / content_policy 等）
                // → 透传给 codex 让它按错误自己处理，不要切号 + 关 WS
                let preview: String = inner_msg.chars().take(120).collect();
                println!(
                    "[Proxy] WS 非限额错误（type={} code={} msg={:?}），透传不切号",
                    msg_type, inner_code, preview
                );
                return false;
            }

            // 有 error 字段且非 null 才判定（response.created 等 in_progress 事件
            // 协议规定带 "error":null，serde_json 的 get() 对 null 也返回 Some(&Null)，
            // 必须显式排除 null，否则会把正常 in_progress 误判成限额、无限切号）
            let response_error_real = val
                .get("response")
                .and_then(|r| r.get("error"))
                .map(|e| !e.is_null())
                .unwrap_or(false);
            let outer_error_real = val.get("error").map(|e| !e.is_null()).unwrap_or(false);
            if response_error_real || outer_error_real {
                println!("[Proxy] WS 限额: 有 error 字段");
                return true;
            }

            // JSON 解析成功但没有 error 字段 → 是合法事件（response.created /
            // codex.rate_limits / response.output_text.delta 等都会嵌 codex
            // system prompt，prompt 里含有 "rate limit" "too many requests"
            // 等子串，绝对不能再走文本兜底，否则任何 in_progress 都会被误判
            // 成限额，触发无限切号循环）
            let _ = msg_type;
            return false;
        }

        // JSON 解析失败时才走文本兜底（极少见：上游发了非 JSON 文本帧）
        // 注意：server_is_overloaded 才是 codex 真正认的（有 _is_），不是 server_overloaded
        if lower.contains("server_is_overloaded")
            || lower.contains("slow_down")
            || lower.contains("usage_limit_reached")
            || lower.contains("usage_not_included")
            || lower.contains("insufficient_quota")
            || lower.contains("hit your usage limit")
            || lower.contains("rate limit reached")
            || lower.contains("too many requests")
            || lower.contains("at capacity")
            || lower.contains("try a different model")
            || lower.contains("model overloaded")
        {
            println!("[Proxy] WS 限额/容量满: 非 JSON 文本兜底匹配");
            return true;
        }
    }
    false
}

/// 上游全局容量错误必须原样交给 Codex。Codex 能识别 `server_is_overloaded` / `slow_down`
/// 并按 transient error 重试；如果代理静默吞掉错误帧只发 Close，remote compact 会把它包装成
/// `502 Bad Gateway: Unknown error`，甚至被下面的断流兜底误合成为 completed。
fn ws_is_global_capacity_only(msg: &tungstenite::Message) -> bool {
    let tungstenite::Message::Text(text) = msg else {
        return false;
    };
    let lower = text.to_lowercase();
    matches_global_capacity(&lower)
        && !PER_ACCOUNT_LIMIT_KEYWORDS
            .iter()
            .any(|kw| lower.contains(kw))
}

/// 封号关键词
const BANNED_KEYWORDS: &[&str] = &[
    "deactivated",
    "banned",
    "suspended",
    "account_deactivated",
    "deactivated_workspace",
];

fn detect_ws_banned(msg: &tungstenite::Message) -> bool {
    if let tungstenite::Message::Text(ref text) = msg {
        let lower = text.to_lowercase();

        // 快速文本匹配
        if !BANNED_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
            return false;
        }

        if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
            let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

            // response.failed / error 类型：必须看内层 error.code / error.message
            // 是否真的是封号。盲目按 type 切号会误判（同 rate_limit 的修复）。
            if msg_type == "response.failed" || msg_type == "error" {
                let error_obj = val
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| val.get("error"));
                let inner_code = error_obj
                    .and_then(|e| e.get("code").or_else(|| e.get("type")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let inner_msg = error_obj
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();

                let hit = BANNED_KEYWORDS
                    .iter()
                    .any(|kw| inner_code.contains(kw) || inner_msg.contains(kw));
                return hit;
            }

            // error 字段里包含封号关键词（同样要排除 null，避免 in_progress 误判）
            let response_error_real = val
                .get("response")
                .and_then(|r| r.get("error"))
                .map(|e| !e.is_null())
                .unwrap_or(false);
            let outer_error_real = val.get("error").map(|e| !e.is_null()).unwrap_or(false);
            if response_error_real || outer_error_real {
                return true;
            }
        }
    }
    false
}

/// 全局过载时代理自己重发请求的退避节奏。旧版 Codex 认不出过载错误帧，
/// 只会报 "websocket closed by server before response.completed"。
const WS_OVERLOAD_BACKOFF_SECS: [u64; 3] = [1, 3, 8];

/// 只在本轮还没有任何产出时重发，避免输出重复或工具被重复调用。
#[derive(Default)]
struct WsOverloadRetry {
    request: Option<tungstenite::Message>,
    generation: u64,
    attempts: usize,
    produced_output: bool,
    /// 已经下发了真正的内容（文本/参数增量或完成的条目）。只收到 `output_item.added`
    /// 这类开头事件时为 false：此时关 WS 让客户端重来，不会重复输出或重复执行工具。
    content_started: bool,
    /// 关掉代理自己的同号重发（新版 Codex 能识别过载帧并自行重试，再重发只会翻倍请求量）。
    resend_disabled: bool,
}

impl WsOverloadRetry {
    fn on_client_message(&mut self, msg: &tungstenite::Message) {
        if ws_event_type(msg).as_deref() == Some("response.create") {
            self.request = Some(msg.clone());
            self.generation += 1;
            self.attempts = 0;
            self.produced_output = false;
            self.content_started = false;
        }
    }

    /// 返回 true 表示上游已开始产出内容。
    fn on_upstream_message(&mut self, msg: &tungstenite::Message) -> bool {
        let produced = ws_event_type(msg).is_some_and(|kind| {
            !kind.starts_with("codex.")
                && !matches!(
                    kind.as_str(),
                    // response.metadata：上游在过载拒绝前也会先发（12-03 实测顺序
                    // created → in_progress → metadata → error → failed），不是内容。
                    "response.created" | "response.in_progress" | "response.metadata"
                        | "response.failed" | "error"
                )
        });
        self.produced_output |= produced;
        self.content_started |= ws_event_type(msg).is_some_and(|kind| {
            kind.ends_with(".delta")
                || kind.ends_with(".done")
                || kind == "response.completed"
        });
        produced
    }

    fn next_retry(&mut self) -> Option<(std::time::Duration, u64, tungstenite::Message)> {
        if self.produced_output || self.resend_disabled {
            return None;
        }
        let secs = *WS_OVERLOAD_BACKOFF_SECS.get(self.attempts)?;
        let request = self.request.clone()?;
        self.attempts += 1;
        Some((std::time::Duration::from_secs(secs), self.generation, request))
    }
}

fn ws_event_type(msg: &tungstenite::Message) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Event {
        #[serde(rename = "type")]
        kind: String,
    }
    let tungstenite::Message::Text(text) = msg else {
        return None;
    };
    serde_json::from_str::<Event>(text).ok().map(|e| e.kind)
}

/// 双向桥接两个 WebSocket 连接
/// - 切号信号 → 断开连接
/// - 检测到限额/封号消息 → 断开连接（代理会在下次连接时预检切号）
async fn bridge_websockets<S1, S2>(
    mut client: S1,
    upstream: S2,
    disconnect: Arc<tokio::sync::Notify>,
    state: Arc<ProxyState>,
    socket_account_id: Option<String>,
    preview_thread: Option<String>,
) where
    S1: futures_util::Stream<Item = Result<tungstenite::Message, tungstenite::Error>>
        + futures_util::Sink<tungstenite::Message, Error = tungstenite::Error>
        + Unpin,
    S2: futures_util::Stream<Item = Result<tungstenite::Message, tungstenite::Error>>
        + futures_util::Sink<tungstenite::Message, Error = tungstenite::Error>
        + Unpin,
{
    // Desktop 0.151 may send session/prewarm frames before the first response.create,
    // and may nest the model under `response.model`. Buffer a bounded prefix until
    // the actual model-bearing frame arrives; deciding from frame 1 routes Gemini
    // into the already-open ChatGPT socket and leaves the Desktop turn hanging.
    let mut pending = std::collections::VecDeque::new();
    let mut pending_bytes = 0usize;
    let detected_model = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for _ in 0..16 {
            let message = client.next().await?;
            pending_bytes += message.as_ref().map_or(0, |frame| frame.len());
            let model = message.as_ref().ok().and_then(ws_message_model);
            let terminal = message
                .as_ref()
                .map(|message| message.is_close())
                .unwrap_or(true);
            pending.push_back(message);
            if model.is_some() || terminal || pending_bytes >= 32 * 1024 * 1024 {
                return model;
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    if detected_model
        .as_deref()
        .map(|model| {
            antigravity_model_available(&state, model)
                || crate::relay_catalog::is_relay_model_slug(model)
        })
        .unwrap_or(false)
    {
        drop(upstream);
        bridge_antigravity_websocket(client, pending, state, detected_model, preview_thread).await;
        return;
    }

    let (mut client_write, client_read) = client.split();
    let (upstream_write, upstream_read) = upstream.split();

    // 在桥接期间记录该 WS 会话用的 session_key（从 client→upstream 的请求消息里提取）
    // 用于在 response.completed 时记 affinity binding。
    let ws_session_key: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let ws_session_key_w = ws_session_key.clone();

    // 本 WS 会话是否在请求 Spark 模型（client→upstream 首帧里嗅探）。Spark 429 不该切号。
    let ws_is_spark = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ws_is_spark_w = ws_is_spark.clone();
    let ws_is_spark_r = ws_is_spark.clone();
    let ws_is_luna_reserve = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ws_is_luna_reserve_w = ws_is_luna_reserve.clone();
    let ws_is_luna_reserve_r = ws_is_luna_reserve.clone();

    // 诊断：每边的帧计数，用于定位"bridge 立刻退出"（Broken pipe 重连噪声）。
    let c2u_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let u2c_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let c2u_count_b = c2u_count.clone();
    let u2c_count_b = u2c_count.clone();

    let overload_retry = Mutex::new(WsOverloadRetry {
        resend_disabled: state.store.lock().is_ok_and(|s| !s.settings.ws_overload_resend),
        ..WsOverloadRetry::default()
    });
    let integrity_turn = Mutex::new(crate::model_integrity::WsTurn::default());
    let throttle_account_id = socket_account_id.clone();
    let ws_identity = client_identity_for_account(&state, socket_account_id.as_deref());

    // 过载重发需要两个方向都能写上游。
    let upstream_write = tokio::sync::Mutex::new(upstream_write);

    let client_to_upstream = async {
        // 首条请求往往包含完整历史。与后续消息共用发送流程，上传时也要读取上游 Ping。
        let mut client_read = futures_util::stream::iter(pending).chain(client_read);
        while let Some(msg) = client_read.next().await {
            match msg {
                Ok(msg) => {
                    let cnt = c2u_count_b.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if cnt == 1 {
                        println!(
                            "[Proxy] WS bridge: 首帧 client→upstream ({} bytes)",
                            msg.len()
                        );
                    }
                    if msg.is_close() {
                        println!("[Proxy] WS bridge: client 发送 Close → 转发 upstream");
                        let _ = upstream_write.lock().await.send(msg).await;
                        break;
                    }
                    // 嗅探 client→upstream 的 JSON 文本，提取 session_key（首次命中即固定）
                    if let tungstenite::Message::Text(ref t) = msg {
                        if let Some((model, session)) = crate::concurrency::ws_create_info(t) {
                            crate::concurrency::ws_turn_begin(Some(&model), session.as_deref());
                            if let Ok(mut turn) = integrity_turn.lock() {
                                turn.on_create(&model);
                            }
                            if let Some(id) = throttle_account_id.as_deref() {
                                throttle_account(&state, id).await;
                            }
                        }
                        // 标记 Spark 模型会话：它的 429 不该触发切号（见 request_is_spark_model）
                        if !ws_is_spark_w.load(std::sync::atomic::Ordering::Relaxed)
                            && request_is_spark_model(t.as_bytes())
                        {
                            ws_is_spark_w.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        if !ws_is_luna_reserve_w.load(std::sync::atomic::Ordering::Relaxed)
                            && current_has_luna_reserve_for_request(&state, t.as_bytes())
                        {
                            ws_is_luna_reserve_w.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        if ws_session_key_w
                            .lock()
                            .map(|g| g.is_none())
                            .unwrap_or(false)
                        {
                            let bytes = t.as_bytes();
                            if let Some(sk) = crate::session_affinity::extract_session_key(
                                bytes,
                                &reqwest::header::HeaderMap::new(),
                            ) {
                                if let Ok(mut g) = ws_session_key_w.lock() {
                                    *g = Some(sk);
                                }
                            }
                        }
                    }
                    let msg = unify_ws_frame(msg, &ws_identity);
                    let msg = tool_previews::frame(preview_thread.as_deref(), msg).await;
                    if let Ok(mut retry) = overload_retry.lock() {
                        retry.on_client_message(&msg);
                    }
                    // 同一条消息的分片不能与过载重发的分片交错。
                    if let Err(e) = send_ws_upload(&mut *upstream_write.lock().await, msg).await {
                        println!("[Proxy] WS bridge: upstream_write.send 失败: {}", e);
                        return Some(false);
                    }
                }
                Err(e) => {
                    println!("[Proxy] WS bridge: client_read Err: {}", e);
                    return matches!(e, tungstenite::Error::Capacity(_)).then_some(true);
                }
            }
        }
        None
    };

    let state_clone = state.clone();
    let ws_session_key_r = ws_session_key.clone();
    let (tx, mut responses) = tokio::sync::mpsc::channel(1);
    let forward_responses = async {
        // 跟踪本轮 response 状态，用于 mid-stream drop 时合成 response.completed
        //
        // 问题背景：codex Desktop 走 WS 看 chatgpt.com 的 Responses 流式输出。
        // 上游 Clash 节点偶尔在 stream 80-95% 处掉 TLS → bridge 退出 → client 收 Close。
        // codex 看不到 response.completed → **从头重发整个 prompt + 重新接收完整输出** →
        // 等于已经产出的内容白白烧 token。
        //
        // 这里追踪三个状态：
        //   - response_id: 从 response.created 抓到的 id
        //   - saw_completed: 已经收到正经的 response.completed
        //   - has_function_call: 看到 tool_call 类事件（这种情况不能合成 completed，
        //     codex 会按 tool_call 路径走，缺数据会卡死）
        //
        // 流结束时（None / Err）若 response_id 存在、未完成、无 tool_call、
        // 且已经流出足够内容（>=20 帧），就给 client 合成一条 response.completed。
        // 用户看到的回答会比真实截止 + 几句，但 **codex 不再重发**。
        let mut response_id: Option<String> = None;
        let mut saw_completed = false;
        let mut saw_any_output = false;
        let mut has_function_call = false;
        let mut forwarded_terminal_error = false;
        let mut upstream_failed = false;
        // 本条 WS 上是否已观测到上游容量过载（server_is_overloaded / at capacity / slow_down）；
        // 过载后上游若直接 Close，绝不能被误计成「静默空响应」进而自动关闭「常规切号」。
        let mut saw_overloaded = false;
        // 已触发重发、但还没等到新产出时暂存的过载错误；上游若就此断开要补给 client。
        let mut held_overload: Option<tungstenite::Message> = None;
        // 代理刚重发过：原响应随后还会补一条 response.failed（同一次过载拒绝的收尾），
        // 不能把它当成新的终止信号透传并关 WS，否则重发白做（12-03 实测）。
        let mut skip_trailing_failed = false;
        while let Some(msg) = responses.recv().await {
            match msg {
                Ok(msg) => {
                    let cnt = u2c_count_b.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if cnt == 1 {
                        println!(
                            "[Proxy] WS bridge: 首帧 upstream→client ({})",
                            describe_ws_msg(&msg)
                        );
                    }
                    // 提取 response 状态：仅扫描 Text 帧关键事件
                    if let tungstenite::Message::Text(ref t) = msg {
                        crate::concurrency::ws_upstream_text(t);
                        let observed = integrity_turn.lock().ok().and_then(|mut turn| turn.on_upstream(t));
                        if let (Some((model, marker)), Some(id)) = (observed, socket_account_id.as_deref()) {
                            crate::model_integrity::observe(
                                &state_clone.store,
                                Some(&state_clone.app_handle),
                                id,
                                &model,
                                marker,
                            );
                        }
                        if response_id.is_none() && t.contains("\"response.created\"") {
                            // 从 JSON 抽 response.id，失败也不影响主流程
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
                                if let Some(id) = v
                                    .get("response")
                                    .and_then(|r| r.get("id"))
                                    .and_then(|i| i.as_str())
                                {
                                    response_id = Some(id.to_string());
                                }
                            }
                        }
                        if t.contains("\"response.completed\"") {
                            saw_completed = true;
                            saw_overloaded = false;
                        }
                        if !saw_any_output
                            && (t.contains("\"response.output_text.delta\"")
                                || t.contains("\"response.function_call_arguments.delta\"")
                                || t.contains("\"response.custom_tool_call_input.delta\"")
                                || t.contains("\"response.reasoning_summary_text.delta\"")
                                || t.contains("\"response.output_item.done\""))
                        {
                            saw_any_output = true;
                        }
                        // tool/function call 进行中：不能合成 completed（codex 等 tool 输出）
                        if !has_function_call
                            && (t.contains("\"function_call\"")
                                || t.contains("\"tool_call\"")
                                || t.contains("response.function_call")
                                || t.contains("response.tool_call"))
                        {
                            has_function_call = true;
                        }
                    }
                    if matches!(&msg, tungstenite::Message::Text(t) if
                        serde_json::from_str::<serde_json::Value>(t).ok()
                            .and_then(|v| v.get("type").and_then(|v| v.as_str()).map(str::to_string))
                            .as_deref() == Some("codex.rate_limits")) {
                        let publish = state_clone.store.lock().ok().is_some_and(|store| {
                            socket_may_publish_quota(store.current.as_deref(), socket_account_id.as_deref())
                        });
                        if !publish { continue; }
                    }
                    // 检测错误：**不要把错误消息转发给 client**（之前的 bug），
                    // 区分两种 case：
                    //   - per-account 限额：本号已耗尽 → 切号 + 关 WS
                    //   - global 容量满：上游全局过载 → 不切号，只关 WS
                    //     codex App 会自动重连，下一次握手如果还容量满就在握手层
                    //     进 backoff retry（同号），别浪费账号
                    if overload_retry
                        .lock()
                        .is_ok_and(|mut retry| retry.on_upstream_message(&msg))
                    {
                        held_overload = None;
                    }
                    // "Codex is at capacity"（turn_rate_limit_exceeded）：本轮还没产出时换号，
                    // 静默关 WS 让客户端重连到新号；已产出则照常透传，避免重复输出。
                    if is_turn_rate_limit(&msg)
                        && overload_retry.lock().is_ok_and(|r| !r.content_started)
                    {
                        switch_on_turn_rate_limit(&state_clone, socket_account_id.as_deref());
                        crate::concurrency::note_current("proxy_switch", "turn_rate_limit_switch");
                        held_overload = None;
                        let _ = client_write.send(tungstenite::Message::Close(None)).await;
                        break;
                    }
                    if detect_ws_rate_limit(&msg) {
                        let is_capacity_only = ws_is_global_capacity_only(&msg);
                        if is_capacity_only {
                            saw_overloaded = true;
                        }
                        if is_capacity_only
                            && skip_trailing_failed
                            && ws_event_type(&msg).as_deref() == Some("response.failed")
                        {
                            skip_trailing_failed = false;
                            println!("[Proxy] WS 过载：跳过原响应的 response.failed 收尾，等待重发结果");
                            continue;
                        }
                        skip_trailing_failed = false;
                        if is_capacity_only {
                            let next = overload_retry
                                .lock()
                                .ok()
                                .and_then(|mut retry| retry.next_retry());
                            if let Some((delay, generation, request)) = next {
                                println!(
                                    "[Proxy] WebSocket 上游过载，{}s 后代理重发请求",
                                    delay.as_secs()
                                );
                                tokio::time::sleep(delay).await;
                                // 等待期间 client 发了新请求：旧错误作废。
                                if overload_retry
                                    .lock()
                                    .is_ok_and(|retry| retry.generation != generation)
                                {
                                    held_overload = None;
                                    continue;
                                }
                                let resend_info = match &request {
                                    tungstenite::Message::Text(t) => crate::concurrency::ws_create_info(t),
                                    _ => None,
                                };
                                match send_ws_upload(&mut *upstream_write.lock().await, request).await {
                                    Ok(()) => {
                                        // 代理自己重发（客户端不知道）：记成新的一次尝试并标注。
                                        let (model, session) = resend_info.unwrap_or_default();
                                        crate::concurrency::ws_turn_begin(Some(&model), session.as_deref());
                                        crate::concurrency::note_current("proxy_retry", &format!("ws_overload_resend_after_{}s", delay.as_secs()));
                                        // 只有 error 帧触发的重发才会有随后的 response.failed 收尾。
                                        skip_trailing_failed =
                                            ws_event_type(&msg).as_deref() == Some("error");
                                        held_overload = Some(msg);
                                        continue;
                                    }
                                    Err(e) => println!("[Proxy] WS 过载重发失败: {}", e),
                                }
                            }
                            held_overload = None;
                            if let Ok(r) = overload_retry.lock() {
                                println!(
                                    "[Proxy] WS 过载未重发：event={:?} produced_output={} attempts={} resend_disabled={}",
                                    ws_event_type(&msg), r.produced_output, r.attempts, r.resend_disabled
                                );
                            }
                            println!(
                                "[Proxy] WebSocket 上游触发 server_is_overloaded（按账号级 503 处理）：冷却并切走当前号，透传错误帧后关闭 WS 以便重连到健康号"
                            );
                            if let Some(aid) = socket_account_id.as_deref() {
                                handle_server_overloaded_account(&state_clone, aid);
                            }
                            // `remote_compaction_v2` 依赖原始 error.code 判断这是可重试的上游
                            // 过载。必须先发 error frame，再发 Close；不能静默截断。
                            if let Err(e) = client_write.send(msg).await {
                                println!("[Proxy] WS 容量错误帧透传失败: {}", e);
                            }
                            forwarded_terminal_error = true;
                        } else if ws_is_spark_r.load(std::sync::atomic::Ordering::Relaxed) {
                            // Spark 模型 429 = Pro 子限额耗尽，与基础额度无关：不切号、不标耗尽，
                            // 只关这条 Spark WS，别把同账号上正常的 gpt-5.5 会话踢走。
                            println!(
                                "[Proxy] WebSocket Spark 模型 429（Pro 子限额耗尽），不切号，仅关此 Spark WS"
                            );
                        } else if ws_is_luna_reserve_r.load(std::sync::atomic::Ordering::Relaxed)
                            && current_has_luna_reserve(&state_clone)
                        {
                            // The cached usage may lag behind the upstream decision. A real
                            // usage_limit_reached is authoritative: mark Reserve depleted and
                            // switch so Codex reconnects with a usable account instead of
                            // leaving its send button disabled on a dead WebSocket.
                            if let Some(id) = socket_account_id.as_deref() {
                                mark_account_luna_reserve_depleted(&state_clone, id);
                            }
                            recover_socket_quota_limit(&state_clone, socket_account_id.as_deref()).await;
                            println!("[Proxy] WebSocket Luna Reserve 已耗尽，切号并关闭此 WS");
                        } else {
                            println!("[Proxy] WebSocket 单号限额，静默切号 + 关 WS");
                            recover_socket_quota_limit(&state_clone, socket_account_id.as_deref()).await;
                        }
                        // 关 client 侧 WS，让 Codex App 干净断开 + 自动重连
                        let _ = client_write.send(tungstenite::Message::Close(None)).await;
                        break;
                    }
                    // 检测封号
                    if detect_ws_banned(&msg) {
                        println!(
                            "[Proxy] WebSocket 检测到封号，静默切号 + 关 WS（不透回 codex）..."
                        );
                        mark_current_banned(&state_clone);
                        if let PickResult::Found { id, .. } = pick_next_account(&state_clone) {
                            let _ = do_switch(&state_clone, &id, SwitchReason::BannedDetected);
                        }
                        let _ = client_write.send(tungstenite::Message::Close(None)).await;
                        break;
                    }

                    // 在 response.completed 文本里抽 usage：记 token_tracker + (可选) 记 affinity
                    if let tungstenite::Message::Text(ref t) = msg {
                        if t.contains("response.completed") {
                            // WS 消息是裸 JSON，不是 "data: ..." SSE 行；预处理一下让
                            // extract_usage_from_sse 能复用
                            let wrapped = format!("data: {}\n\n", t);
                            if let Some(mut usage) =
                                crate::token_tracker::extract_usage_from_sse(wrapped.as_bytes(), "")
                            {
                                let cur_id = socket_account_id.clone().unwrap_or_default();
                                let cache_pct = if usage.input_tokens > 0 {
                                    (usage.cached_input_tokens as f64 / usage.input_tokens as f64)
                                        * 100.0
                                } else {
                                    0.0
                                };
                                println!(
                                    "[Proxy] WS Token: input={} cached={} ({:.0}%) output={} model={} account={}",
                                    usage.input_tokens,
                                    usage.cached_input_tokens,
                                    cache_pct,
                                    usage.output_tokens,
                                    usage.model,
                                    if cur_id.is_empty() { "?" } else { &cur_id }
                                );
                                if usage.output_tokens > 0 && !cur_id.is_empty() {
                                    clear_text_empty_response(&state_clone.store, Some(&state_clone.app_handle), &cur_id);
                                }
                                // WS 路径也一样：每次 response.completed 就记 binding，
                                // 不要求 cache 命中（详见 session_affinity::record_cache_hit）。
                                let sk_for_record = ws_session_key_r
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.as_ref().cloned())
                                    .unwrap_or_default();
                                if !sk_for_record.is_empty() && !cur_id.is_empty() {
                                    state_clone.session_affinity.record_cache_hit(
                                        &sk_for_record,
                                        &cur_id,
                                        usage.cached_input_tokens,
                                    );
                                }
                                usage.account_id = cur_id;
                                usage.session_key = sk_for_record;
                                state_clone.tracker.record(usage);
                            }
                        }
                    }

                    if msg.is_close() {
                        if let tungstenite::Message::Close(ref cf) = msg {
                            println!("[Proxy] WS bridge: upstream 发送 Close: {:?}", cf);
                        }
                        if let Some(error) = held_overload.take() {
                            let _ = client_write.send(error).await;
                            forwarded_terminal_error = true;
                        }
                        let _ = client_write.send(msg).await;
                        break;
                    }

                    // 完整透传本轮终止帧后再切号，避免中断进行中的输出。
                    let completed = matches!(&msg, tungstenite::Message::Text(t) if
                        serde_json::from_str::<serde_json::Value>(t).ok()
                            .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
                            .as_deref() == Some("response.completed"));
                    if let Err(e) = client_write.send(msg).await {
                        println!("[Proxy] WS bridge: client_write.send 失败: {}", e);
                        break;
                    }
                    if completed
                        && !ws_is_spark_r.load(Ordering::Relaxed)
                        && !ws_is_luna_reserve_r.load(Ordering::Relaxed)
                        && {
                            switch_credits_to_subscription(&state_clone);
                            state_clone.store.lock().ok().is_some_and(|store| {
                                socket_account_id.as_deref().is_some_and(|id| {
                                    store.current.as_deref() != Some(id)
                                        && crate::subscription_candidate_before_credits(&store, id).is_some()
                                })
                            })
                        }
                    {
                        let _ = client_write.send(tungstenite::Message::Close(None)).await;
                        break;
                    }
                }
                Err(e) => {
                    upstream_failed = true;
                    println!("[Proxy] WS bridge: upstream_read Err: {}", e);
                    break;
                }
            }
        }
        // 重发后上游直接断开：把原过载错误补给 client，保持原有行为。
        if let Some(error) = held_overload.take() {
            let _ = client_write.send(error).await;
            let _ = client_write.send(tungstenite::Message::Close(None)).await;
            forwarded_terminal_error = true;
        }
        // 流结束：判断要不要给 client 合成一条 response.completed 防止 codex 全量 retry
        let frames = u2c_count_b.load(std::sync::atomic::Ordering::Relaxed);
        println!(
            "[Proxy] WS bridge: upstream loop ended — frames={} response_id={:?} saw_completed={} has_function_call={}",
            frames, response_id, saw_completed, has_function_call
        );
        // A transport failure is never proof of a completed response. Signal
        // the break explicitly and let the client decide whether to resume.
        if upstream_failed && !forwarded_terminal_error {
            close_failed_bridge(&mut client_write, false).await;
        } else if !forwarded_terminal_error && !saw_completed && !has_function_call && frames >= 20 {
            // 即使 response_id 没抓到，也合成一条（用 generated id）—— 反正 codex 看的是
            // type=response.completed 就当一轮 done，不会拒绝
            let rid = response_id.clone().unwrap_or_else(|| {
                format!("resp_synthetic_{}", chrono::Utc::now().timestamp_millis())
            });
            let synthetic = serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": rid,
                    "object": "response",
                    "status": "completed",
                    "incomplete_details": {
                        "reason": "upstream_stream_dropped_proxy_synthesized"
                    }
                },
            });
            let text = synthetic.to_string();
            println!(
                "[Proxy] WS bridge: upstream 中途断（u→c={} 帧 rid={}），\
                 合成 response.completed 防止 codex 全量 retry 烧 token",
                frames, rid
            );
            let _ = client_write
                .send(tungstenite::Message::Text(text.into()))
                .await;
            // 主动发 Close 让 codex 干净收尾（不会 reconnect）
            let _ = client_write.send(tungstenite::Message::Close(None)).await;
        } else if forwarded_terminal_error {
            println!("[Proxy] WS bridge: 已透传上游 terminal error，不合成 response.completed");
        } else if !saw_completed {
            if saw_overloaded {
                if let Some(aid) = socket_account_id.as_deref() {
                    handle_server_overloaded_account(&state_clone, aid);
                }
                println!(
                    "[Proxy] WS bridge: upstream 过载后断开（u→c={} 帧），按 server_is_overloaded 短冷却处理，不计静默空响应",
                    frames
                );
            } else if should_record_ws_silent_empty(
                saw_completed,
                saw_any_output,
                response_id.is_some(),
                frames,
                saw_overloaded,
            ) {
                if let Some(aid) = socket_account_id.as_deref() {
                    if record_text_risk_signal(&state_clone.store, Some(&state_clone.app_handle), aid, RiskSignalKind::SilentEmpty) {
                        switch_away_from_risk_account(&state_clone, aid);
                    }
                }
            }
            println!(
                "[Proxy] WS bridge: upstream 中途断（u→c={} 帧 has_fn_call={} saw_output={} saw_overloaded={} → 不合成，codex 会 retry）",
                frames, has_function_call, saw_any_output, saw_overloaded
            );
        }
    };

    let upstream_to_client = async {
        tokio::pin!(forward_responses);
        tokio::select! {
            _ = &mut forward_responses => {}
            // 上游关闭后仍需转发队列中的最后一条消息或错误。
            _ = read_ws_upstream(upstream_read, tx) => forward_responses.await,
        }
    };

    tokio::select! {
        failure = client_to_upstream => {
            if let Some(oversized) = failure {
                close_failed_bridge(&mut client_write, oversized).await;
            }
            println!(
                "[Proxy] WS bridge 退出: client_to_upstream（c→u={} u→c={}）",
                c2u_count.load(std::sync::atomic::Ordering::Relaxed),
                u2c_count.load(std::sync::atomic::Ordering::Relaxed)
            );
        },
        _ = upstream_to_client => {
            println!(
                "[Proxy] WS bridge 退出: upstream_to_client（c→u={} u→c={}）",
                c2u_count.load(std::sync::atomic::Ordering::Relaxed),
                u2c_count.load(std::sync::atomic::Ordering::Relaxed)
            );
        },
        _ = disconnect.notified() => {
            println!(
                "[Proxy] WS bridge 退出: disconnect notified（c→u={} u→c={}）",
                c2u_count.load(std::sync::atomic::Ordering::Relaxed),
                u2c_count.load(std::sync::atomic::Ordering::Relaxed)
            );
        },
    }
}

fn should_record_ws_silent_empty(
    saw_completed: bool,
    saw_any_output: bool,
    has_response_id: bool,
    frames: u64,
    saw_overloaded: bool,
) -> bool {
    !saw_completed && !saw_overloaded && !saw_any_output && has_response_id && frames > 0
}

fn ws_message_model(message: &tungstenite::Message) -> Option<String> {
    let tungstenite::Message::Text(text) = message else {
        return None;
    };
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    value
        .get("model")
        .or_else(|| value.pointer("/response/model"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

fn routing_hint_model(headers: &hyper::HeaderMap) -> Option<String> {
    headers
        .get("x-codex-routing-hint")?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| {
            part.trim()
                .strip_prefix("model=")
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
        })
}

fn model_ws_body(
    text: &str,
    model_hint: Option<&str>,
) -> Result<Option<serde_json::Value>, String> {
    let mut frame: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    match frame.get("type").and_then(serde_json::Value::as_str) {
        Some("response.create") => {}
        Some("response.append") => {
            return Err("This provider bridge requires response.create with complete input".into())
        }
        _ => return Ok(None),
    }
    let mut body = frame
        .get_mut("response")
        .filter(|v| v.is_object())
        .map(std::mem::take)
        .unwrap_or(frame);
    if body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .is_none_or(str::is_empty)
    {
        if let Some(model) = model_hint {
            body["model"] = serde_json::json!(model);
        }
    }
    Ok(Some(body))
}

async fn bridge_antigravity_websocket<S>(
    mut client: S,
    mut pending: std::collections::VecDeque<Result<tungstenite::Message, tungstenite::Error>>,
    state: Arc<ProxyState>,
    mut model_hint: Option<String>,
    preview_thread: Option<String>,
) where
    S: futures_util::Stream<Item = Result<tungstenite::Message, tungstenite::Error>>
        + futures_util::Sink<tungstenite::Message, Error = tungstenite::Error>
        + Unpin,
{
    let proxy_port = state.listen_port;
    let http = match reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(300))
        .build()
    {
        Ok(client) => client,
        Err(_) => return,
    };
    loop {
        let message = match pending.pop_front() {
            Some(message) => Some(message),
            None => client.next().await,
        };
        let Some(message) = message else {
            break;
        };
        if let Some(model) = message.as_ref().ok().and_then(ws_message_model) {
            model_hint = Some(model);
        }
        let message = match message {
            Ok(frame) => tool_previews::frame(preview_thread.as_deref(), frame).await,
            Err(_) => break,
        };
        match message {
            tungstenite::Message::Text(text) => {
                if let Err(error) = execute_antigravity_ws_frame(
                    &http,
                    proxy_port,
                    text.as_str(),
                    &mut client,
                    model_hint.as_deref(),
                )
                .await
                {
                    let _ = client
                        .send(tungstenite::Message::Text(
                            serde_json::json!({
                                "type":"response.failed", "sequence_number":0,
                                "response":{"id":"","object":"response","status":"failed","output":[],
                                    "error":{"code":"server_error","message":error}}
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                    break;
                }
            }
            tungstenite::Message::Ping(payload) => {
                let _ = client.send(tungstenite::Message::Pong(payload)).await;
            }
            tungstenite::Message::Close(frame) => {
                let _ = client.send(tungstenite::Message::Close(frame)).await;
                break;
            }
            _ => {}
        }
    }
}

async fn execute_antigravity_ws_frame<S>(
    http: &reqwest::Client,
    proxy_port: u16,
    text: &str,
    client: &mut S,
    model_hint: Option<&str>,
) -> Result<(), String>
where
    S: futures_util::Sink<tungstenite::Message, Error = tungstenite::Error> + Unpin,
{
    let Some(mut body) = model_ws_body(text, model_hint)? else {
        return Ok(());
    };
    println!(
        "[ModelWS] model={} generate={} input_items={}",
        body.get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("missing"),
        body.get("generate")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        body.get("input")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len)
            .unwrap_or(0)
    );
    if body.get("generate").and_then(serde_json::Value::as_bool) == Some(false) {
        // This bridge is stateless. A nonempty synthetic id would invite Codex
        // to send incremental input for a server-side history we never stored.
        let id = String::new();
        for event in [
            serde_json::json!({"type":"response.created","response":{"id":id,"object":"response","status":"in_progress","output":[]}}),
            serde_json::json!({"type":"response.completed","response":{"id":id,"object":"response","status":"completed","output":[]}}),
        ] {
            client
                .send(tungstenite::Message::Text(event.to_string().into()))
                .await
                .map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if let Some(object) = body.as_object_mut() {
        object.remove("type");
        object.insert("stream".to_string(), serde_json::Value::Bool(true));
    }
    let response = http
        .post(format!("http://127.0.0.1:{proxy_port}/v1/responses"))
        .header(PREVIEWS_CHECKED, "1")
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Model upstream HTTP {status}"));
    }
    let mut stream = response.bytes_stream();
    let mut buffer = Vec::new();
    while let Some(chunk) = stream.next().await {
        buffer.extend_from_slice(&chunk.map_err(|error| error.to_string())?);
        while let Some(data) = pop_sse_data(&mut buffer) {
            if data == b"[DONE]" {
                return Ok(());
            }
            client
                .send(tungstenite::Message::Text(
                    String::from_utf8_lossy(&data).into_owned().into(),
                ))
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// 把 WS Message 简单描述成一行：诊断 log 不要打全文（response.created 单帧 >20KB）。
fn describe_ws_msg(msg: &tungstenite::Message) -> String {
    match msg {
        tungstenite::Message::Text(t) => {
            let bytes = t.as_bytes();
            let preview_end = bytes.len().min(80);
            let preview = String::from_utf8_lossy(&bytes[..preview_end]);
            format!("Text {}B preview={:?}", bytes.len(), preview)
        }
        tungstenite::Message::Binary(b) => format!("Binary {}B", b.len()),
        tungstenite::Message::Ping(b) => format!("Ping {}B", b.len()),
        tungstenite::Message::Pong(b) => format!("Pong {}B", b.len()),
        tungstenite::Message::Close(cf) => format!("Close {:?}", cf),
        tungstenite::Message::Frame(_) => "Frame(raw)".to_string(),
    }
}

// ────────────────────────────────────────────────────────────────
// chat_completions Relay 翻译路径
// ────────────────────────────────────────────────────────────────

/// 取 body 里的 `model` 字段（已经经过 model_map / fallback 重写）。
fn extract_model_from_body(body: &Bytes) -> String {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
        .unwrap_or_else(|| "glm-5.1".to_string())
}

/// 把 base_url（如 `https://open.bigmodel.cn/api/coding/paas/v4`）拼成
/// `<base>/chat/completions`。返回 (URL, host)。
fn build_chat_completions_url(base_url: &str) -> Option<(String, String)> {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let host = url::Url::parse(trimmed)
        .ok()
        .and_then(|u| u.host_str().map(String::from))?;
    Some((format!("{}/chat/completions", trimmed), host))
}

fn is_stepfun_plan_base_url(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url.trim_end_matches('/')) else {
        return false;
    };
    url.scheme() == "https"
        && url.host_str() == Some("api.stepfun.com")
        && url.path().trim_end_matches('/') == "/step_plan/v1"
}

/// 把厂商自家 chat_completions 错误体翻译成 codex 能识别的标准 OpenAI 错误。
///
/// codex CLI 收到 `/v1/responses` 4xx 时按 OpenAI 错误格式 `{error:{code,message,type}}`
/// 解析；命中 `context_length_exceeded` 会触发自动 compact、命中 `usage_limit_reached`
/// 会显示限额提示。各家厂商的 400 错误体格式不一（GLM 1261 / MiMo 自己的 code / DeepSeek
/// 又是另一套），不归一化的话 codex 解析失败 → "正在思考一下然后退出"。
///
/// 命中规则按 message 关键字（按厂商收集到的实际错误文案）；都不命中 → 原样透回。
/// 如果传入 `provider`（chat_completions 路径都能 detect_provider 拿到），会进一步从
/// `provider_quirks::enhance_error_hint` 取一条用户向操作提示，追加到 message 末尾。
fn normalize_chat_completions_error(
    status: reqwest::StatusCode,
    body: &[u8],
    provider: crate::provider_quirks::RelayProvider,
) -> (reqwest::StatusCode, Bytes) {
    // 解析失败 / 上游本来就没返回 JSON → 透传
    let v: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return (status, Bytes::copy_from_slice(body)),
    };
    let msg = v
        .pointer("/error/message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let code = v
        .pointer("/error/code")
        .and_then(|v| {
            v.as_str()
                .map(String::from)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    let hint = crate::provider_quirks::enhance_error_hint(provider, &msg);

    // 关键字探测（按已知厂商错误文案积累）
    let is_context_overflow = msg.contains("prompt exceeds max length")    // GLM 1261
        || msg.contains("maximum context length")                          // OpenAI/DeepSeek
        || msg.contains("context length")
        || msg.contains("token limit")
        || msg.contains("too many tokens")
        || msg.contains("input too long")
        || msg.contains("超出")
        || msg.contains("超过")
        || code == "1261";

    let is_rate_limit = msg.contains("rate limit")
        || msg.contains("usage limit")
        || msg.contains("quota")
        || msg.contains("rate_limit");

    let with_hint = |base: &str| -> String {
        match hint {
            Some(h) => format!("{} {}", base, h),
            None => base.to_string(),
        }
    };
    let original_msg = v
        .pointer("/error/message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let normalized: Option<serde_json::Value> = if is_context_overflow {
        Some(serde_json::json!({
            "error": {
                "type": "invalid_request_error",
                "code": "context_length_exceeded",
                "message": with_hint(&format!("Upstream rejected request: prompt is too long for this model. (Original: {})",
                    if original_msg.is_empty() { "context length exceeded".to_string() } else { original_msg.clone() })),
                "param": null,
            }
        }))
    } else if is_rate_limit {
        Some(serde_json::json!({
            "error": {
                "type": "rate_limit_error",
                "code": "usage_limit_reached",
                "message": with_hint(if original_msg.is_empty() { "Rate limit reached" } else { &original_msg }),
                "param": null,
            }
        }))
    } else if hint.is_some() {
        // 没命中 context_overflow / rate_limit，但 provider hint 命中（比如 MiMo
        // webSearchEnabled 这种）：保留原 error type，把 hint 追加到 message。
        let original_obj = v
            .get("error")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let mut error_obj = original_obj.as_object().cloned().unwrap_or_default();
        error_obj.insert(
            "message".to_string(),
            serde_json::Value::String(with_hint(&original_msg)),
        );
        Some(serde_json::json!({"error": error_obj}))
    } else {
        None
    };

    match normalized {
        Some(json) => {
            let new_status = if is_rate_limit && status.as_u16() != 429 {
                reqwest::StatusCode::TOO_MANY_REQUESTS
            } else if is_context_overflow {
                reqwest::StatusCode::BAD_REQUEST
            } else {
                status
            };
            let bytes = serde_json::to_vec(&json).unwrap_or_default();
            let reason = if is_context_overflow {
                "context_length_exceeded"
            } else if is_rate_limit {
                "usage_limit_reached"
            } else {
                "provider_hint_added"
            };
            eprintln!(
                "[Proxy] 归一化上游错误 {} → {} ({}{})",
                status.as_u16(),
                new_status.as_u16(),
                reason,
                if hint.is_some() {
                    ", with provider hint"
                } else {
                    ""
                }
            );
            (new_status, Bytes::from(bytes))
        }
        None => (status, Bytes::copy_from_slice(body)),
    }
}

async fn handle_chat_completions_relay_websocket(
    state: Arc<ProxyState>,
    relay: RelayRoute,
    mut req: Request<Incoming>,
) -> Result<Response<ProxyBody>, Infallible> {
    let ws_key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let accept_key = tungstenite::handshake::derive_accept_key(ws_key.as_bytes());
    let on_upgrade = hyper::upgrade::on(&mut req);
    let req_headers = req.headers().clone();
    let preview_thread = tool_previews::thread_id(&req_headers);

    let response = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("Upgrade", "websocket")
        .header("Connection", "Upgrade")
        .header("Sec-WebSocket-Accept", accept_key)
        .body(full_body(Bytes::new()))
        .unwrap_or_else(|_| error_response(StatusCode::INTERNAL_SERVER_ERROR, "101 构建失败"));

    let disconnect = state.ws_disconnect.clone();
    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(u) => u,
            Err(e) => {
                eprintln!("[Proxy] chat relay WS upgrade 失败: {}", e);
                return;
            }
        };
        let io = TokioIo::new(upgraded);
        let mut client_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            io,
            tungstenite::protocol::Role::Server,
            Some(client_ws_config()),
        )
        .await;
        println!("[Proxy] chat_completions Relay WS 适配器已连接");
        {
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/codex-relay-debug.log")
                .and_then(|mut f| {
                    std::io::Write::write_all(&mut f, b"[ENTRY] WS adapter connected\n")
                });
        }

        loop {
            // 同时监听：client 下一个消息 / 切号或路由变更触发的 ws_disconnect
            let next_msg = tokio::select! {
                m = client_ws.next() => m,
                _ = disconnect.notified() => {
                    println!("[Proxy] chat_completions Relay WS 收到 ws_disconnect，主动关闭让 codex 重连");
                    let _ = client_ws
                        .send(tungstenite::Message::Close(None))
                        .await;
                    break;
                }
            };
            let Some(msg) = next_msg else {
                break;
            };
            let msg = match msg {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("[Proxy] chat relay WS 读取失败: {}", e);
                    break;
                }
            };
            let msg = tool_previews::frame(preview_thread.as_deref(), msg).await;
            // DEBUG: print every message type received
            let kind = match &msg {
                tungstenite::Message::Text(t) => format!("Text({}B)", t.len()),
                tungstenite::Message::Binary(b) => format!("Binary({}B)", b.len()),
                tungstenite::Message::Ping(_) => "Ping".to_string(),
                tungstenite::Message::Pong(_) => "Pong".to_string(),
                tungstenite::Message::Close(c) => format!("Close({:?})", c),
                tungstenite::Message::Frame(_) => "Frame".to_string(),
            };
            println!("[Proxy] chat relay WS 收到 client msg: {}", kind);
            match msg {
                tungstenite::Message::Text(text) => {
                    if let Err(e) = handle_chat_relay_ws_text(
                        &state,
                        &relay,
                        &req_headers,
                        text.as_str(),
                        &mut client_ws,
                    )
                    .await
                    {
                        eprintln!("[Proxy] chat relay WS handler 返错: {}", e);
                        let err_evt = serde_json::json!({
                            "type": "error",
                            "error": {
                                "type": "proxy_error",
                                "code": "chat_relay_ws_error",
                                "message": e,
                            }
                        });
                        let _ = client_ws
                            .send(tungstenite::Message::Text(err_evt.to_string().into()))
                            .await;
                    }
                }
                tungstenite::Message::Ping(p) => {
                    let _ = client_ws.send(tungstenite::Message::Pong(p)).await;
                }
                tungstenite::Message::Close(c) => {
                    let _ = client_ws.send(tungstenite::Message::Close(c)).await;
                    break;
                }
                _ => {}
            }
        }
        println!("[Proxy] chat_completions Relay WS 适配器已关闭");
    });

    Ok(response)
}

async fn handle_chat_relay_ws_text<S>(
    state: &Arc<ProxyState>,
    relay: &RelayRoute,
    req_headers: &hyper::HeaderMap,
    text: &str,
    client_ws: &mut tokio_tungstenite::WebSocketStream<S>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let event: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid websocket json: {}", e))?;
    let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if event_type != "response.create" {
        println!("[Proxy] chat relay WS 忽略客户端事件 type={}", event_type);
        return Ok(());
    }

    // codex 0.x WS 协议有两种 response.create 形态：
    //   旧（≤0.129）：{ type: "response.create", response: { model, input, ... } }
    //   新（≥0.130 Desktop）：{ type: "response.create", model, input, instructions, ... } 平铺
    // 兼容两种：优先 nested `response`，否则把整个 event 去掉 type 字段当 body。
    let mut response_body = if let Some(nested) = event.get("response").cloned() {
        nested
    } else {
        // 平铺：clone 整个 event，去掉 type 字段
        let mut v = event.clone();
        if let Some(obj) = v.as_object_mut() {
            obj.remove("type");
        }
        v
    };
    if let Some(obj) = response_body.as_object_mut() {
        obj.insert("stream".to_string(), serde_json::Value::Bool(true));
    }

    let body_bytes = Bytes::from(
        serde_json::to_vec(&response_body).map_err(|e| format!("serialize response: {}", e))?,
    );
    let body_for_translate = rewrite_model_in_body(
        &body_bytes,
        relay.model_map.as_ref(),
        relay.model_fallback.as_deref(),
    );
    let model = extract_model_from_body(&body_for_translate);
    let (mut chat_body, mut translator_state) =
        crate::relay_translate::translate_request(&body_for_translate, &model)
            .map_err(|e| format!("translator 请求处理失败: {}", e))?;

    eprintln!(
        "[Proxy] chat relay WS 翻译后 body 前200字符: {}",
        String::from_utf8_lossy(&chat_body[..chat_body.len().min(200)])
    );

    let base = relay
        .base_url
        .as_deref()
        .ok_or_else(|| "Relay base_url 未配置".to_string())?;
    crate::provider_quirks::preprocess_chat_body(
        crate::provider_quirks::detect_provider(Some(base)),
        &mut chat_body,
    );
    let (upstream_url, upstream_host) =
        build_chat_completions_url(base).ok_or_else(|| "Relay base_url 解析失败".to_string())?;

    let mut headers = build_chat_relay_upstream_headers(&upstream_host);
    let api_key = relay.api_key.clone().unwrap_or_default();
    if !api_key.is_empty() {
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key)) {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
    }
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.remove(reqwest::header::CONTENT_LENGTH);
    headers.remove(reqwest::header::CONTENT_ENCODING);

    println!(
        "[Proxy] → relay translate (chat_completions WS): {} (model={})",
        upstream_url, translator_state.model
    );
    // DEBUG: dump request to log file
    {
        let debug_line = format!(
            "[WS] url={} model={} body_len={} webSearchEnabled_in_body={}\n",
            upstream_url,
            translator_state.model,
            chat_body.len(),
            String::from_utf8_lossy(&chat_body).contains("webSearchEnabled")
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/codex-relay-debug.log")
            .and_then(|mut f| std::io::Write::write_all(&mut f, debug_line.as_bytes()));
        // Dump first 500 chars of body
        let preview = String::from_utf8_lossy(&chat_body[..chat_body.len().min(500)]);
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/codex-relay-debug.log")
            .and_then(|mut f| {
                std::io::Write::write_all(
                    &mut f,
                    format!("  body_preview: {}\n\n", preview).as_bytes(),
                )
            });
    }
    let upstream_resp = state
        .client
        .post(&upstream_url)
        .headers(headers)
        .body(chat_body)
        .send()
        .await
        .map_err(|e| format!("relay 上游连接失败: {}", e))?;

    let status = upstream_resp.status();
    if status != reqwest::StatusCode::OK {
        let bytes = upstream_resp.bytes().await.unwrap_or_default();
        let preview: String = String::from_utf8_lossy(&bytes).chars().take(512).collect();
        return Err(format!("relay 上游 {}: {}", status.as_u16(), preview));
    }

    send_sse_events_as_ws_json(
        client_ws,
        crate::relay_translate::emit_created(&translator_state),
    )
    .await?;

    if !is_sse_response(&upstream_resp) {
        let bytes = upstream_resp.bytes().await.unwrap_or_default();
        let out = crate::relay_translate::translate_sync_response(&translator_state, &bytes)
            .map_err(|e| format!("sync 响应翻译失败: {}", e))?;
        let response_obj: serde_json::Value =
            serde_json::from_slice(&out).map_err(|e| format!("sync json parse: {}", e))?;
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": response_obj,
        });
        client_ws
            .send(tungstenite::Message::Text(completed.to_string().into()))
            .await
            .map_err(|e| format!("websocket send failed: {}", e))?;
        return Ok(());
    }

    let mut upstream_stream = upstream_resp.bytes_stream();
    let mut buf = crate::relay_translate::ChatSseBuffer::new();
    let mut saw_done = false;
    while !saw_done {
        match upstream_stream.next().await {
            Some(Ok(chunk)) => {
                buf.push(&chunk);
                for e in buf.drain_events() {
                    match e {
                        crate::relay_translate::ChatSseEvent::Done => {
                            saw_done = true;
                            break;
                        }
                        crate::relay_translate::ChatSseEvent::Data(payload) => {
                            for translated in crate::relay_translate::handle_chunk(
                                &mut translator_state,
                                &payload,
                            ) {
                                send_sse_events_as_ws_json(client_ws, translated).await?;
                            }
                        }
                    }
                }
            }
            Some(Err(e)) => return Err(format!("relay SSE 上游错误: {}", e)),
            None => break,
        }
    }
    send_sse_events_as_ws_json(
        client_ws,
        crate::relay_translate::emit_completed(&mut translator_state),
    )
    .await?;
    Ok(())
}

async fn send_sse_events_as_ws_json<S>(
    client_ws: &mut tokio_tungstenite::WebSocketStream<S>,
    bytes: Vec<u8>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let text = String::from_utf8_lossy(&bytes);
    for block in text.split("\n\n") {
        for line in block.lines() {
            if let Some(data) = line.strip_prefix("data: ") {
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                client_ws
                    .send(tungstenite::Message::Text(data.to_string().into()))
                    .await
                    .map_err(|e| format!("websocket send failed: {}", e))?;
            }
        }
    }
    Ok(())
}

async fn handle_chat_completions_relay(
    state: Arc<ProxyState>,
    relay: RelayRoute,
    method: hyper::Method,
    path_and_query: String,
    req_headers: hyper::HeaderMap,
    body_bytes: Bytes,
) -> Response<ProxyBody> {
    let path_lc = path_and_query.split('?').next().unwrap_or("").to_string();

    if is_responses_compact_path(&path_lc) {
        return relay_compaction_unavailable_response();
    }

    // Step Plan 有官方 OpenAI-compatible /models；直接返回它的原生 step-* 列表，
    // 不把 gpt-* 别名映射成固定模型。其它 chat relay 仍保留本地最小兜底。
    if method == hyper::Method::GET && (path_lc == "/v1/models" || path_lc.ends_with("/models")) {
        if is_stepfun_plan_base_url(relay.base_url.as_deref().unwrap_or("")) {
            let base = relay
                .base_url
                .as_deref()
                .unwrap_or("")
                .trim_end_matches('/');
            let upstream_url = format!("{}/models", base);
            let host = match url::Url::parse(base)
                .ok()
                .and_then(|url| url.host_str().map(String::from))
            {
                Some(host) => host,
                None => {
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        "StepFun base_url 无法解析 host",
                    )
                }
            };
            let mut headers = build_chat_relay_upstream_headers(&host);
            let api_key = relay.api_key.clone().unwrap_or_default();
            if !api_key.is_empty() {
                if let Ok(value) =
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key))
                {
                    headers.insert(reqwest::header::AUTHORIZATION, value);
                }
            }
            match state
                .client
                .get(&upstream_url)
                .headers(headers)
                .send()
                .await
            {
                Ok(response) => return build_stream_response(response, None, None, None),
                Err(error) => {
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        &format!("StepFun /models 请求失败: {}", error),
                    )
                }
            }
        }
        let default_model = relay
            .model_fallback
            .clone()
            .unwrap_or_else(|| "glm-5.1".to_string());
        let body = crate::relay_translate::synthetic_models_response(&default_model);
        return Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(full_body(Bytes::from(body)))
            .unwrap_or_else(|_| {
                error_response(StatusCode::INTERNAL_SERVER_ERROR, "models 响应构建失败")
            });
    }

    // 仅翻译 /v1/responses；其它 path 透传到 base_url + path（保留历史行为）。
    let is_responses_call = path_lc == "/v1/responses" || path_lc.ends_with("/responses");
    let base = match relay.base_url.as_deref() {
        Some(b) if !b.is_empty() => b,
        _ => return error_response(StatusCode::SERVICE_UNAVAILABLE, "Relay base_url 未配置"),
    };

    if !is_responses_call {
        // 透传：直接打 base + path（不翻译）
        let trimmed = base.trim_end_matches('/');
        let upstream_url = format!("{}{}", trimmed, path_and_query);
        let host = match url::Url::parse(trimmed)
            .ok()
            .and_then(|u| u.host_str().map(String::from))
        {
            Some(h) => h,
            None => return error_response(StatusCode::BAD_GATEWAY, "Relay base_url 无法解析 host"),
        };
        let base_headers = build_upstream_headers(&req_headers, &host);
        let token = relay.api_key.clone().unwrap_or_default();
        match forward_with_token(
            &state,
            &method,
            &upstream_url,
            &base_headers,
            &body_bytes,
            &token,
        )
        .await
        {
            Ok(resp) => {
                return build_stream_response(resp, Some(state.tracker.clone()), None, None)
            }
            Err(e) => {
                return error_response(StatusCode::BAD_GATEWAY, &format!("上游连接失败: {}", e))
            }
        }
    }

    // DEBUG: log HTTP relay entry
    {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/codex-relay-debug.log")
            .and_then(|mut f| {
                std::io::Write::write_all(
                    &mut f,
                    format!(
                        "[HTTP-ENTRY] path={} body_len={}\n",
                        path_and_query,
                        body_bytes.len()
                    )
                    .as_bytes(),
                )
            });
    }
    // 翻译请求体
    if body_bytes.is_empty() {
        eprintln!(
            "[Proxy] relay translate 收到空 body | method={} path={} headers.content_type={:?} content_length={:?}",
            method,
            path_and_query,
            req_headers.get(hyper::header::CONTENT_TYPE),
            req_headers.get(hyper::header::CONTENT_LENGTH),
        );
        return error_response(
            StatusCode::BAD_REQUEST,
            "translator: empty request body on /v1/responses (expected codex Responses payload)",
        );
    }
    // codex CLI 0.130+ 默认 zstd 压缩 request body（也可能 gzip）。先按 Content-Encoding 解压。
    let content_encoding = req_headers
        .get(hyper::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase());
    let body_for_translate: Bytes = match content_encoding.as_deref() {
        Some("zstd") | Some("x-zstd") => match zstd::decode_all(body_bytes.as_ref()) {
            Ok(out) => Bytes::from(out),
            Err(e) => {
                eprintln!(
                    "[Proxy] relay translate zstd 解压失败: {} body_len={}",
                    e,
                    body_bytes.len()
                );
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("translator: zstd decompress failed: {}", e),
                );
            }
        },
        Some("gzip") | Some("x-gzip") => {
            use std::io::Read;
            let mut decoder = flate2::read::GzDecoder::new(body_bytes.as_ref());
            let mut out = Vec::with_capacity(body_bytes.len() * 4);
            match decoder.read_to_end(&mut out) {
                Ok(_) => Bytes::from(out),
                Err(e) => {
                    eprintln!(
                        "[Proxy] relay translate gzip 解压失败: {} body_len={}",
                        e,
                        body_bytes.len()
                    );
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &format!("translator: gzip decompress failed: {}", e),
                    );
                }
            }
        }
        Some("deflate") => {
            use std::io::Read;
            let mut decoder = flate2::read::DeflateDecoder::new(body_bytes.as_ref());
            let mut out = Vec::with_capacity(body_bytes.len() * 4);
            match decoder.read_to_end(&mut out) {
                Ok(_) => Bytes::from(out),
                Err(e) => {
                    eprintln!("[Proxy] relay translate deflate 解压失败: {}", e);
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        &format!("translator: deflate decompress failed: {}", e),
                    );
                }
            }
        }
        _ => body_bytes.clone(),
    };
    // codex CLI 0.130+ 把 body 用 zstd 压缩 → 顶层 rewrite_model_in_body 那次没改成
    // （它在解压之前跑，JSON 解析失败原样返回）。这里解压后必须再 rewrite 一次，
    // 否则上游会收到 codex 的 gpt-5.5 / gpt-5-codex 报"模型不存在"。
    let body_for_translate = rewrite_model_in_body(
        &body_for_translate,
        relay.model_map.as_ref(),
        relay.model_fallback.as_deref(),
    );
    let model = extract_model_from_body(&body_for_translate);
    let (mut chat_body, mut translator_state) = match crate::relay_translate::translate_request(
        &body_for_translate,
        &model,
    ) {
        Ok(x) => x,
        Err(e) => {
            let head_len = body_for_translate.len().min(160);
            let head_str = String::from_utf8_lossy(&body_for_translate[..head_len]);
            eprintln!(
                    "[Proxy] relay translate 请求失败: {} | method={} path={} encoding={:?} body_len={} body_head={:?}",
                    e,
                    method,
                    path_and_query,
                    content_encoding,
                    body_for_translate.len(),
                    head_str,
                );
            return error_response(
                StatusCode::BAD_REQUEST,
                &format!("translator 请求处理失败: {}", e),
            );
        }
    };

    let (upstream_url, upstream_host) = match build_chat_completions_url(base) {
        Some(x) => x,
        None => return error_response(StatusCode::BAD_GATEWAY, "Relay base_url 解析失败"),
    };
    crate::provider_quirks::preprocess_chat_body(
        crate::provider_quirks::detect_provider(Some(base)),
        &mut chat_body,
    );

    // chat_completions 专用：tight whitelist，不带 codex 私有 header（GLM 等 WAF
    // 看到 codex 私有 header 会 405），强制注入 Relay api_key
    let mut headers = build_chat_relay_upstream_headers(&upstream_host);
    let api_key = relay.api_key.clone().unwrap_or_default();
    if !api_key.is_empty() {
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", api_key)) {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
    }
    // chat/completions 上游永远要 application/json
    if let Ok(ct) = reqwest::header::HeaderValue::from_str("application/json") {
        headers.insert(reqwest::header::CONTENT_TYPE, ct);
    }
    headers.remove(reqwest::header::CONTENT_LENGTH);
    // 我们已经把客户端的 zstd/gzip 请求体解压并重新编码成 plain JSON，
    // 必须把原 Content-Encoding 头去掉，否则上游会按 zstd 再尝试解码失败。
    headers.remove(reqwest::header::CONTENT_ENCODING);

    let body_bytes_chat = Bytes::from(chat_body);
    println!(
        "[Proxy] → relay translate (chat_completions): {} {} (model={}, stream={})",
        method, upstream_url, translator_state.model, translator_state.stream_requested
    );
    // DEBUG: dump HTTP request to log file
    {
        let debug_line = format!(
            "[HTTP] url={} model={} body_len={} webSearchEnabled_in_body={}\n",
            upstream_url,
            translator_state.model,
            body_bytes_chat.len(),
            String::from_utf8_lossy(&body_bytes_chat).contains("webSearchEnabled")
        );
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/codex-relay-debug.log")
            .and_then(|mut f| std::io::Write::write_all(&mut f, debug_line.as_bytes()));
        let preview = String::from_utf8_lossy(&body_bytes_chat[..body_bytes_chat.len().min(500)]);
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("/tmp/codex-relay-debug.log")
            .and_then(|mut f| {
                std::io::Write::write_all(
                    &mut f,
                    format!("  body_preview: {}\n\n", preview).as_bytes(),
                )
            });
    }

    let upstream_resp = match state
        .client
        .request(
            reqwest::Method::from_bytes(method.as_str().as_bytes())
                .unwrap_or(reqwest::Method::POST),
            &upstream_url,
        )
        .headers(headers)
        .body(body_bytes_chat.to_vec())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("relay 上游连接失败: {}", e),
            )
        }
    };

    let status = upstream_resp.status();
    if status != reqwest::StatusCode::OK {
        let bytes = upstream_resp.bytes().await.unwrap_or_default();
        let preview: String = String::from_utf8_lossy(&bytes).chars().take(512).collect();
        eprintln!(
            "[Proxy] relay 上游 {} {} body: {}",
            status.as_u16(),
            upstream_url,
            preview
        );
        // 归一化：把厂商自家的 400 错误体翻译成 codex 能识别的 OpenAI 标准格式。
        // 否则 codex 解析失败会"思考一下然后退出"（GLM 1261 / DeepSeek too_long_input
        // / MiMo 自有错误码 都不是 OpenAI 格式 → codex 不认）。
        let provider = crate::provider_quirks::detect_provider(relay.base_url.as_deref());
        let (status_out, body_out) = normalize_chat_completions_error(status, &bytes, provider);
        return Response::builder()
            .status(status_out.as_u16())
            .header("content-type", "application/json")
            .body(full_body(body_out))
            .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "上游响应构建失败"));
    }

    let is_sse = is_sse_response(&upstream_resp);
    if !is_sse {
        // sync /chat/completions 响应 → 翻译成 Responses-shape JSON
        let bytes = upstream_resp.bytes().await.unwrap_or_default();
        match crate::relay_translate::translate_sync_response(&translator_state, &bytes) {
            Ok(out) => {
                return Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(full_body(Bytes::from(out)))
                    .unwrap_or_else(|_| {
                        error_response(StatusCode::INTERNAL_SERVER_ERROR, "sync 响应构建失败")
                    });
            }
            Err(e) => {
                eprintln!("[Proxy] relay sync 翻译失败: {}", e);
                // 翻译失败 → 透传原 chat 响应（codex 端可能不认识，但起码有信号）
                return Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(full_body(bytes))
                    .unwrap_or_else(|_| {
                        error_response(StatusCode::INTERNAL_SERVER_ERROR, "sync 透传失败")
                    });
            }
        }
    }

    // SSE → 启 task 边读边翻译，channel 推到下游
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(16);
    let mut upstream_stream = upstream_resp.bytes_stream();

    // 先发 response.created
    let _ = tx
        .send(Bytes::from(crate::relay_translate::emit_created(
            &translator_state,
        )))
        .await;

    tokio::spawn(async move {
        let mut buf = crate::relay_translate::ChatSseBuffer::new();
        let mut saw_done = false;
        while !saw_done {
            let next = upstream_stream.next().await;
            match next {
                Some(Ok(chunk)) => {
                    buf.push(&chunk);
                    let evts = buf.drain_events();
                    for e in evts {
                        match e {
                            crate::relay_translate::ChatSseEvent::Done => {
                                saw_done = true;
                                break;
                            }
                            crate::relay_translate::ChatSseEvent::Data(payload) => {
                                let translated = crate::relay_translate::handle_chunk(
                                    &mut translator_state,
                                    &payload,
                                );
                                for tev in translated {
                                    if tx.send(Bytes::from(tev)).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                Some(Err(e)) => {
                    eprintln!("[Proxy] relay SSE 上游错误: {}", e);
                    break;
                }
                None => break,
            }
        }
        let done = crate::relay_translate::emit_completed(&mut translator_state);
        let _ = tx.send(Bytes::from(done)).await;
    });

    let body_stream: ByteStream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|item| (Ok::<Bytes, reqwest::Error>(item), rx))
    })
    .boxed();

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(
        reqwest::header::CACHE_CONTROL,
        reqwest::header::HeaderValue::from_static("no-cache"),
    );

    build_stream_response_from_parts(
        reqwest::StatusCode::OK,
        headers,
        Bytes::new(),
        body_stream,
        Some(state.tracker.clone()),
        None,
        None,
    )
}

fn relay_compaction_unavailable_response() -> Response<ProxyBody> {
    let body = serde_json::json!({
        "error": {
            "type": "rate_limit_error",
            "code": "compaction_not_supported",
            "message": "This chat-completions Relay cannot provide Responses compaction; Codex may continue without this compaction attempt."
        }
    });
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", "application/json")
        .body(full_body(Bytes::from(body.to_string())))
        .unwrap_or_else(|_| error_response(StatusCode::TOO_MANY_REQUESTS, "compaction unavailable"))
}

/// 当所有 ChatGPT OAuth 账号都关闭了「常规切号」（`text_auto_switch_enabled == false`）时，
/// 拦截普通文本请求在本软件内直接返回 503，不把任何请求发往 OpenAI 上游。
/// - 只要至少有 1 个 ChatGPT OAuth 账号开启了常规切号，就放行。
/// - 当前激活账号为 Relay / OpenAI Key 时不受此开关限制。
fn text_pool_all_disabled(store: &AccountStore) -> bool {
    if let Some(current_id) = store.current.as_deref() {
        if let Some(acc) = store.accounts.get(current_id) {
            if !acc.is_chatgpt_oauth() {
                return false;
            }
        }
    }
    let mut has_chatgpt = false;
    for acc in store.accounts.values() {
        if acc.is_chatgpt_oauth() {
            has_chatgpt = true;
            if acc.text_auto_switch_enabled {
                return false;
            }
        }
    }
    has_chatgpt
}

fn text_pool_all_disabled_response(state: &ProxyState) -> Option<Response<ProxyBody>> {
    let blocked = state
        .store
        .lock()
        .map(|s| text_pool_all_disabled(&s))
        .unwrap_or(false);
    if blocked {
        println!("[Proxy] 所有 ChatGPT 账号均未开启常规切号，文本请求已在本地拦截（返回 503 无可用账号）");
        Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "[Codex Switcher] 所有账号均未开启常规切号，当前无可用文本账号（请求已在本地拦截）。",
        ))
    } else {
        None
    }
}

fn error_response(status: StatusCode, message: &str) -> Response<ProxyBody> {
    let body = serde_json::json!({
        "error": {
            "message": message,
            "type": "proxy_error",
            "code": status.as_u16(),
        }
    });

    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(Bytes::from(body.to_string())))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(full_body(Bytes::from("internal error")))
                .unwrap()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ws_upload_answers_ping_before_finishing_one_large_message() {
        use tokio_tungstenite::WebSocketStream;
        use tungstenite::{protocol::Role, Message};

        for binary in [false, true] {
            let (a, b) = tokio::io::duplex(1024);
            let proxy = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
            let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            let (mut writer, reader) = proxy.split();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            // The first fragment ends inside a multibyte character.
            let text = format!(
                "{}界{}",
                "x".repeat(WS_UPLOAD_CHUNK - 1),
                "y".repeat(4 * WS_UPLOAD_CHUNK)
            );
            let original = if binary {
                Message::Binary(text.into_bytes().into())
            } else {
                Message::Text(text.into())
            };
            let upload = original.clone();
            let bridge = async {
                let send = send_ws_upload(&mut writer, upload);
                tokio::pin!(send);
                // Stall the writer before injecting the server's control frame.
                assert!(futures_util::poll!(&mut send).is_pending());
                tokio::select! {
                    result = &mut send => result.unwrap(),
                    _ = read_ws_upstream(reader, tx) => panic!("upstream disconnected during upload"),
                }
                assert!(
                    rx.try_recv().is_err(),
                    "Ping must stay on the upstream connection"
                );
            };
            let server = async {
                let ping = Bytes::from_static(b"probe");
                peer.send(Message::Ping(ping.clone())).await.unwrap();
                let first = peer.next().await.unwrap().unwrap();
                assert!(
                    matches!(first, Message::Pong(ref data) if data == &ping),
                    "the whole upload blocked the keepalive reply"
                );
                assert_eq!(peer.next().await.unwrap().unwrap(), original);
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(bridge, server);
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn ws_upstream_forwards_data_and_terminal_frame_in_order() {
        use tungstenite::Message;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let source =
            futures_util::stream::iter([Ok(Message::text("response")), Ok(Message::Close(None))]);
        let pump = read_ws_upstream(source, tx);
        let receive = async {
            assert_eq!(rx.recv().await.unwrap().unwrap(), Message::text("response"));
            assert!(matches!(rx.recv().await, Some(Ok(Message::Close(None)))));
            assert!(rx.recv().await.is_none());
        };
        tokio::join!(pump, receive);
    }

    #[tokio::test]
    async fn local_ws_accepts_history_frames_and_signals_capacity_errors() {
        use tokio_tungstenite::WebSocketStream;
        use tungstenite::protocol::{frame::coding::CloseCode, Role};
        let config = client_ws_config();
        assert_eq!(config.max_frame_size, Some(32 * 1024 * 1024));
        assert_eq!(config.max_message_size, tungstenite::protocol::WebSocketConfig::default().max_message_size);
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut server = WebSocketStream::from_raw_socket(a, Role::Server, Some(config)).await;
        let mut client = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let len = 16 * 1024 * 1024 + 1;
        let (sent, received) = tokio::join!(
            client.send(tungstenite::Message::binary(vec![0; len])),
            server.next()
        );
        sent.unwrap();
        assert_eq!(received.unwrap().unwrap().len(), len);
        close_failed_bridge(&mut server, true).await;
        let Some(Ok(tungstenite::Message::Close(Some(frame)))) = client.next().await else {
            panic!("expected an explicit close frame");
        };
        assert_eq!(frame.code, CloseCode::Size);
    }

    fn models_gzip_fixture(body: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn models_transport_augmented_catalog_requires_full_body() {
        let mut inbound = hyper::HeaderMap::new();
        let conditions = [
            ("if-none-match", "W/\"native-revision\""),
            ("if-modified-since", "Mon, 01 Dec 2025 12:00:00 GMT"),
            ("if-match", "\"native-revision\""),
            ("if-unmodified-since", "Mon, 01 Dec 2025 12:00:00 GMT"),
            ("if-range", "\"native-revision\""),
            ("range", "bytes=0-9"),
        ];
        for (name, value) in conditions {
            inbound.insert(name, value.parse().unwrap());
        }
        inbound.append("if-none-match", "\"another-revision\"".parse().unwrap());
        inbound.insert("accept", "application/json".parse().unwrap());
        inbound.insert("user-agent", "catalog-test".parse().unwrap());
        inbound.insert("authorization", "Bearer downstream-fixture".parse().unwrap());
        inbound.insert("cookie", "session=fixture".parse().unwrap());
        let native = build_upstream_headers(&inbound, CHATGPT_HOST);
        let augmented = build_augmented_models_headers(&inbound, CHATGPT_HOST);
        for (name, _) in conditions {
            assert_eq!(native.get_all(name), inbound.get_all(name));
            assert!(
                !augmented.contains_key(name),
                "native condition survived: {name}"
            );
        }
        for (name, expected) in [
            ("accept", "application/json"),
            ("user-agent", "catalog-test"),
            ("host", CHATGPT_HOST),
            ("accept-encoding", "identity"),
        ] {
            assert_eq!(augmented[name], expected);
        }
        assert!(!augmented.contains_key("authorization"));
        assert!(!augmented.contains_key("cookie"));
    }

    #[tokio::test]
    async fn models_transport_augmented_refresh_does_not_reuse_native_304() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(|req: Request<Incoming>| async move {
                let unchanged = req.headers().contains_key("if-none-match")
                    || req.headers().contains_key("if-modified-since");
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(if unchanged { 304 } else { 200 })
                        .header("content-type", "application/json")
                        .header("etag", "W/\"native-revision\"")
                        .header("last-modified", "Mon, 01 Dec 2025 12:00:00 GMT")
                        .body(Full::new(if unchanged {
                            Bytes::new()
                        } else {
                            Bytes::from_static(br#"{"models":[{"slug":"native-model"}]}"#)
                        }))
                        .unwrap(),
                )
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
        let client = Client::builder()
            .no_proxy()
            .http1_only()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        let url = format!("http://{addr}/models");
        let native = client.get(&url).send().await.unwrap();
        assert_eq!(native.status(), StatusCode::OK);
        let mut refresh = hyper::HeaderMap::new();
        refresh.insert("if-none-match", native.headers()["etag"].clone());
        refresh.insert("if-modified-since", native.headers()["last-modified"].clone());
        native.bytes().await.unwrap();
        let cached = client
            .get(&url)
            .headers(build_upstream_headers(&refresh, &addr.to_string()))
            .send()
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert!(cached.bytes().await.unwrap().is_empty());
        let augmented = client
            .get(&url)
            .headers(build_augmented_models_headers(&refresh, &addr.to_string()))
            .send()
            .await
            .unwrap();
        assert_eq!(augmented.status(), StatusCode::OK);
        let catalog: serde_json::Value = augmented.json().await.unwrap();
        assert_eq!(catalog["models"][0]["slug"], "native-model");
        server.abort();
    }

    #[tokio::test]
    async fn models_transport_decoded_cache_metadata_stays_consistent_on_304() {
        let body = br#"{"models":[]}"#;
        for etag in ["\"native-revision\"", "W/\"native-revision\""] {
            let upstream = Response::builder()
                .header("content-encoding", "gzip")
                .header("etag", etag)
                .body(models_gzip_fixture(body))
                .unwrap()
                .into();
            let decoded = decode_models_response(upstream).await.unwrap();
            assert_eq!(decoded.headers()["etag"], "W/\"native-revision\"");
            assert_eq!(decoded.bytes().await.unwrap().as_ref(), body);
            for encoding in [None, Some("gzip")] {
                let mut builder = Response::builder()
                    .status(304)
                    .header("etag", etag)
                    .header("cache-control", "private, max-age=60")
                    .header("content-length", "123");
                if let Some(encoding) = encoding {
                    builder = builder.header("content-encoding", encoding);
                }
                let upstream = builder.body(Vec::new()).unwrap().into();
                let decoded = decode_models_response(upstream).await.unwrap();
                let (headers, body) = buffer_upstream_response(decoded).await.unwrap();
                let forwarded =
                    response_builder_with_upstream_headers(StatusCode::NOT_MODIFIED, &headers)
                        .body(full_body(body))
                        .unwrap();
                assert_eq!(forwarded.status(), StatusCode::NOT_MODIFIED);
                assert_eq!(forwarded.headers()["etag"], "W/\"native-revision\"");
                assert_eq!(forwarded.headers()["cache-control"], "private, max-age=60");
                assert!(!forwarded.headers().contains_key("content-encoding"));
                assert!(!forwarded.headers().contains_key("content-length"));
                assert!(forwarded
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .is_empty());
            }
        }
    }

    #[tokio::test]
    async fn models_transport_decodes_gzip_and_preserves_etag() {
        let body = br#"{"models":[{"slug":"fixture-model"}]}"#;
        let compressed = models_gzip_fixture(body);
        let upstream: reqwest::Response = Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .header("content-encoding", "gzip")
            .header("content-length", compressed.len())
            .header("etag", "W/\"catalog-revision\"")
            .header("cache-control", "private, no-store")
            .body(compressed)
            .unwrap()
            .into();
        let decoded = decode_models_response(upstream).await.unwrap();
        assert_eq!(decoded.headers()["etag"], "W/\"catalog-revision\"");
        assert_eq!(decoded.headers()["cache-control"], "private, no-store");
        assert!(!decoded.headers().contains_key("content-encoding"));
        assert!(!decoded.headers().contains_key("content-length"));
        let headers = decoded.headers().clone();
        let decoded_body = decoded.bytes().await.unwrap();
        assert_eq!(decoded_body.as_ref(), body);
        // The JSON capacity inspection must not discard catalog freshness metadata.
        let forwarded = response_builder_with_upstream_headers(StatusCode::OK, &headers)
            .body(full_body(decoded_body))
            .unwrap();
        assert_eq!(forwarded.headers()["etag"], "W/\"catalog-revision\"");
        assert_eq!(forwarded.headers()["cache-control"], "private, no-store");
        assert_eq!(
            forwarded
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            body
        );
    }

    #[tokio::test]
    async fn models_transport_keeps_uncompressed_status_and_body() {
        for encoding in [None, Some("identity")] {
            let mut builder = Response::builder()
                .status(503)
                .header("retry-after", "7")
                .header("etag", "\"identity-revision\"");
            if let Some(encoding) = encoding {
                builder = builder.header("content-encoding", encoding);
            }
            let upstream: reqwest::Response = builder.body("fixture failure").unwrap().into();
            let decoded = decode_models_response(upstream).await.unwrap();
            assert_eq!(decoded.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(decoded.headers()["retry-after"], "7");
            assert_eq!(decoded.headers()["etag"], "\"identity-revision\"");
            assert_eq!(decoded.bytes().await.unwrap().as_ref(), b"fixture failure");
        }
    }

    #[tokio::test]
    async fn models_transport_rejects_unsupported_encoding_and_large_wire_body() {
        let unsupported: reqwest::Response = Response::builder()
            .header("content-encoding", "br")
            .body("fixture")
            .unwrap()
            .into();
        assert!(decode_models_response(unsupported).await.is_err());
        let oversized: reqwest::Response = Response::builder()
            .header("content-encoding", "gzip")
            .body(vec![0_u8; MODELS_COMPRESSED_LIMIT + 1])
            .unwrap()
            .into();
        let error = decode_models_response(oversized).await.unwrap_err();
        assert!(error.contains("exceeds size limit"));
    }

    #[tokio::test]
    async fn models_transport_propagates_body_read_errors() {
        let stream = futures_util::stream::iter([Err::<Bytes, _>(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "fixture interrupted",
        ))]);
        let upstream: reqwest::Response = Response::builder()
            .header("content-encoding", "gzip")
            .body(reqwest::Body::wrap_stream(stream))
            .unwrap()
            .into();
        assert!(decode_models_response(upstream).await.is_err());
    }

    #[test]
    fn models_transport_rejects_truncated_and_oversized_gzip() {
        let mut raw = models_gzip_fixture(br#"{"models":[]}"#);
        raw.truncate(raw.len() - 4);
        assert!(decode_models_gzip(&raw).is_err());
        let oversized = models_gzip_fixture(&vec![b'x'; MODELS_DECODED_LIMIT + 1]);
        assert!(decode_models_gzip(&oversized).is_err());
    }

    #[test]
    fn models_transport_only_negotiates_gzip_for_native_catalog() {
        let url = "https://chatgpt.com/backend-api/codex/models?client_version=fixture";
        let mut headers = reqwest::header::HeaderMap::new();
        assert!(is_chatgpt_models_request(&Method::GET, url, &headers));
        for method in [Method::POST, Method::HEAD, Method::OPTIONS] {
            assert!(!is_chatgpt_models_request(&method, url, &headers));
        }
        for url in [
            "https://chatgpt.com/backend-api/codex/responses",
            "https://chatgpt.com/backend-api/codex/responses/compact",
            "https://fixture.invalid/backend-api/codex/models",
            "http://chatgpt.com/backend-api/codex/models",
            "https://chatgpt.com:8443/backend-api/codex/models",
            "https://chatgpt.com/backend-api/codex/models/",
        ] {
            assert!(!is_chatgpt_models_request(&Method::GET, url, &headers));
        }
        headers.insert("range", "bytes=0-9".parse().unwrap());
        assert!(!is_chatgpt_models_request(&Method::GET, url, &headers));
    }

    #[tokio::test]
    async fn models_transport_keeps_bodyless_statuses_and_cache_metadata() {
        for status in [204, 205] {
            let upstream: reqwest::Response = Response::builder()
                .status(status)
                .header("content-encoding", "gzip")
                .header("etag", "\"fixture-revision\"")
                .header("cache-control", "private, max-age=60")
                .body(Vec::new())
                .unwrap()
                .into();
            let decoded = decode_models_response(upstream).await.unwrap();
            assert_eq!(decoded.status().as_u16(), status);
            assert_eq!(decoded.headers()["content-encoding"], "gzip");
            assert_eq!(decoded.headers()["etag"], "\"fixture-revision\"");
            assert_eq!(decoded.headers()["cache-control"], "private, max-age=60");
            assert!(decoded.bytes().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn models_transport_decodes_error_statuses_without_reclassifying_them() {
        for status in [401, 403, 429, 502, 503] {
            let upstream: reqwest::Response = Response::builder()
                .status(status)
                .header("content-encoding", "GZip")
                .header("content-type", "application/problem+json")
                .header("retry-after", "7")
                .body(models_gzip_fixture(br#"{"error":"fixture"}"#))
                .unwrap()
                .into();
            let decoded = decode_models_response(upstream).await.unwrap();
            assert_eq!(decoded.status().as_u16(), status);
            assert_eq!(decoded.headers()["retry-after"], "7");
            assert_eq!(
                decoded.headers()["content-type"],
                "application/problem+json"
            );
            assert_eq!(
                decoded.bytes().await.unwrap().as_ref(),
                br#"{"error":"fixture"}"#
            );
        }
    }

    #[tokio::test]
    async fn models_transport_rejects_stacked_encodings_and_partial_gzip() {
        for encodings in [vec!["gzip, br"], vec!["gzip", "br"], vec!["gzip", "gzip"]] {
            let mut builder = Response::builder();
            for encoding in encodings {
                builder = builder.header("content-encoding", encoding);
            }
            let upstream = builder
                .body(models_gzip_fixture(b"fixture"))
                .unwrap()
                .into();
            assert!(decode_models_response(upstream).await.is_err());
        }
        let partial = Response::builder()
            .status(206)
            .header("content-encoding", "gzip")
            .header("content-range", "bytes 0-3/100")
            .body(models_gzip_fixture(b"part"))
            .unwrap()
            .into();
        assert!(decode_models_response(partial).await.is_err());
    }

    #[tokio::test]
    async fn models_transport_bounds_identity_and_chunked_bodies() {
        for (encoding, limit) in [
            ("identity", MODELS_DECODED_LIMIT),
            ("gzip", MODELS_COMPRESSED_LIMIT),
        ] {
            let stream = futures_util::stream::iter([
                Ok::<_, std::io::Error>(Bytes::from(vec![0_u8; limit])),
                Ok(Bytes::from_static(b"x")),
            ]);
            let upstream = Response::builder()
                .header("content-encoding", encoding)
                .body(reqwest::Body::wrap_stream(stream))
                .unwrap()
                .into();
            let error = decode_models_response(upstream).await.unwrap_err();
            assert!(error.contains("exceeds size limit"));
        }
        let upstream = Response::builder()
            .body(vec![0_u8; MODELS_DECODED_LIMIT + 1])
            .unwrap()
            .into();
        assert!(decode_models_response(upstream).await.is_err());
        let upstream = Response::builder()
            .body(vec![0_u8; MODELS_DECODED_LIMIT])
            .unwrap()
            .into();
        let decoded = decode_models_response(upstream).await.unwrap();
        assert_eq!(decoded.bytes().await.unwrap().len(), MODELS_DECODED_LIMIT);
    }

    #[test]
    fn models_transport_checks_gzip_integrity_members_and_exact_decoded_limit() {
        let raw = models_gzip_fixture(&vec![b'x'; MODELS_DECODED_LIMIT]);
        assert_eq!(
            decode_models_gzip(&raw).unwrap().len(),
            MODELS_DECODED_LIMIT
        );
        let mut raw = models_gzip_fixture(b"first");
        raw.extend(models_gzip_fixture(b"second"));
        assert_eq!(decode_models_gzip(&raw).unwrap(), b"firstsecond");
        raw.push(0);
        assert!(decode_models_gzip(&raw).is_err());
        let mut corrupt = models_gzip_fixture(b"fixture");
        let crc_offset = corrupt.len() - 8;
        corrupt[crc_offset] ^= 1;
        assert!(decode_models_gzip(&corrupt).is_err());
    }

    #[tokio::test]
    async fn models_transport_interrupted_inspection_returns_502() {
        for status in [200, 502] {
            let stream = futures_util::stream::iter([
                Ok(Bytes::from_static(b"{\"partial\":")),
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "fixture interrupted",
                )),
            ]);
            let upstream = Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(reqwest::Body::wrap_stream(stream))
                .unwrap()
                .into();
            let error = buffer_upstream_response(upstream).await.unwrap_err();
            assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
            let body = error.into_body().collect().await.unwrap().to_bytes();
            assert!(!body.is_empty());
            assert!(!body.starts_with(b"{\"partial\":"));
        }
    }

    #[tokio::test]
    async fn models_transport_inspection_preserves_body_status_and_content_type() {
        let upstream = Response::builder()
            .status(502)
            .header("content-type", "text/plain")
            .header("cache-control", "no-store")
            .body("fixture unavailable")
            .unwrap()
            .into();
        let (headers, body) = buffer_upstream_response(upstream).await.unwrap();
        let forwarded = response_builder_with_upstream_headers(StatusCode::BAD_GATEWAY, &headers)
            .body(full_body(body))
            .unwrap();
        assert_eq!(forwarded.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(forwarded.headers()["content-type"], "text/plain");
        assert_eq!(forwarded.headers()["cache-control"], "no-store");
        assert_eq!(
            forwarded.into_body().collect().await.unwrap().to_bytes(),
            "fixture unavailable"
        );
    }

    #[tokio::test]
    async fn models_transport_shared_headers_do_not_buffer_sse() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("content-type", "text/event-stream".parse().unwrap());
        let rest = futures_util::stream::pending::<Result<Bytes, reqwest::Error>>().boxed();
        let response = build_stream_response_from_parts(
            StatusCode::OK,
            headers,
            Bytes::from_static(b"data: fixture\n\n"),
            rest,
            None,
            None,
            None,
        );
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let mut body = response.into_body();
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame.into_data().unwrap(), "data: fixture\n\n");
    }

    #[test]
    fn models_transport_buffered_headers_drop_old_framing() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("content-length", "123".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("connection", "keep-alive".parse().unwrap());
        headers.insert("etag", "\"revision\"".parse().unwrap());
        headers.insert("set-cookie", "session=fixture".parse().unwrap());
        headers.insert("chatgpt-account-id", "fixture-account".parse().unwrap());
        let response = response_builder_with_upstream_headers(StatusCode::OK, &headers)
            .body(())
            .unwrap();
        assert_eq!(response.headers()["etag"], "\"revision\"");
        assert!(!response.headers().contains_key("content-length"));
        assert!(!response.headers().contains_key("transfer-encoding"));
        assert!(!response.headers().contains_key("connection"));
        assert!(!response.headers().contains_key("set-cookie"));
        assert!(!response.headers().contains_key("chatgpt-account-id"));
    }

    #[test]
    fn empty_streak_switches_after_threshold_with_global_gap() {
        let mut s = EmptyStreaks::default();
        let t0 = 1_000_000;
        // 中间有一次成功就清零。
        for _ in 0..EMPTY_SWITCH_THRESHOLD - 1 {
            assert!(!s.empty("a", t0));
        }
        s.ok("a");
        for _ in 0..EMPTY_SWITCH_THRESHOLD - 1 {
            assert!(!s.empty("a", t0));
        }
        assert!(s.empty("a", t0), "连续到阈值应切号");
        // 另一个号紧接着也到阈值：在最小间隔内不再切。
        for _ in 0..EMPTY_SWITCH_THRESHOLD {
            assert!(!s.empty("b", t0 + 10));
        }
        // 过了间隔，下一次空响应就会切。
        assert!(s.empty("b", t0 + EMPTY_SWITCH_MIN_GAP_SECS));
    }

    #[test]
    fn threshold_switch_respects_active_session_preference() {
        // 默认以上下文为准：有活跃会话时推迟预切。
        assert!(threshold_defers_for_session(true, false));
        assert!(!threshold_defers_for_session(false, false));
        // 阈值优先：有活跃会话也照切。
        assert!(!threshold_defers_for_session(true, true));
        assert!(!crate::account::AppSettings::default().proxy_threshold_switch_active_sessions);
    }

    async fn assert_rewritten_request_headers_roundtrip(original_len: usize, body: Bytes) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = service_fn(move |req: Request<Incoming>| {
                let tx = tx.clone();
                async move {
                    let declared = req.headers().get("content-length")
                        .and_then(|v| v.to_str().ok()).unwrap().parse::<usize>().unwrap();
                    let received = req.into_body().collect().await.unwrap().to_bytes();
                    tx.lock().unwrap().take().unwrap().send((declared, received)).unwrap();
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                }
            });
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
        });
        let mut inbound = hyper::HeaderMap::new();
        inbound.insert("content-length", original_len.to_string().parse().unwrap());
        inbound.insert("content-type", "application/json".parse().unwrap());
        let headers = build_upstream_headers(&inbound, &addr.to_string());
        let response = Client::builder().no_proxy().http1_only()
            .timeout(std::time::Duration::from_secs(2)).build().unwrap()
            .post(format!("http://{addr}/responses")).headers(headers).body(body.clone())
            .send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap(), Bytes::from_static(b"ok"));
        let (declared, received) = rx.await.unwrap();
        assert_eq!(declared, body.len());
        assert_eq!(received, body, "rewritten JSON must arrive without truncation or padding");
        server.abort();
    }

    #[tokio::test]
    async fn rewritten_request_headers_recompute_shortened_pi_body_length() {
        let original = Bytes::from_static(br#"{"model":"gpt-6-luna","max_output_tokens":256,"input":"hello"}"#);
        let mut headers = hyper::HeaderMap::new();
        headers.insert("x-pi-agent-sdk", "1".parse().unwrap());
        let rewritten = normalize_chatgpt_responses_body(&original, "/v1/responses", &headers);
        assert!(rewritten.len() < original.len());
        assert_rewritten_request_headers_roundtrip(original.len(), rewritten).await;
    }

    #[tokio::test]
    async fn rewritten_request_headers_recompute_grown_body_length() {
        assert_rewritten_request_headers_roundtrip(
            br#"{"model":"x"}"#.len(),
            Bytes::from_static(br#"{"model":"gpt-6-luna","input":"keep the complete request"}"#),
        ).await;
    }

    #[tokio::test]
    async fn empty_chat_is_an_explicit_correlated_502() {
        let response = empty_chat_response("test-request");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(response.headers()["x-switcher-request-id"], "test-request");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "upstream_empty_response");
        assert_eq!(value["error"]["request_id"], "test-request");
        for content in [serde_json::Value::Null, serde_json::json!(""), serde_json::json!("  ")] {
            assert!(!chat_has_output(&serde_json::json!({"choices":[{"message":{"content":content,"tool_calls":[]}}]})));
        }
        assert!(chat_has_output(&serde_json::json!({"choices":[{"message":{"tool_calls":[{"id":"call"}]}}]})));
        assert!(chat_has_output(&serde_json::json!({"choices":[{"message":{"content":"answer"}}]})));
    }

    #[test]
    fn empty_chat_preview_redacts_secrets_before_unicode_truncation() {
        let raw = "access_token\":\"secret-value\" Bearer bearer-value sk-api-secret eyJabc.payload.signature actual-secret 中文";
        let preview = upstream_preview(raw, "actual-secret");
        for secret in ["secret-value", "bearer-value", "sk-api-secret", "eyJabc.payload.signature", "actual-secret"] {
            assert!(!preview.contains(secret), "secret survived: {secret}");
        }
        assert_eq!(upstream_preview(&"图".repeat(400), "").chars().count(), 300);
    }

    #[test]
    fn remote_stale_current_cannot_bypass_free_account_opt_out() {
        let mut store = AccountStore::default();
        let account = store.add_account("remote".into(), serde_json::json!({"tokens":{"access_token":"eyJ.test"}}), None);
        let id = account.id.clone();
        store.accounts.get_mut(&id).unwrap().cached_quota = Some(serde_json::from_value(serde_json::json!({
            "five_hour_left":100.0,"weekly_left":100.0,"five_hour_reset":"later","weekly_reset":"later",
            "plan_type":"free","updated_at":Utc::now()
        })).unwrap());
        assert!(!remote_auto_switch_allowed(&store, &id));
        store.settings.allow_auto_switch_to_free = true;
        assert!(remote_auto_switch_allowed(&store, &id));
        store.settings.allow_auto_switch_to_free = false;
        store.accounts.get_mut(&id).unwrap().cached_quota.as_mut().unwrap().plan_type = "pro".into();
        assert!(remote_auto_switch_allowed(&store, &id));
        assert!(!remote_auto_switch_allowed(&store, "missing"));
    }

    // Real sockets and wall time catch the original reqwest total-timeout bug.
    // Run explicitly: cargo test server_forward_stream -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "190 second streaming acceptance test"]
    async fn server_forward_stream_survives_three_minutes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let sender = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            socket.read(&mut request).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").await.unwrap();
            for _ in 0..19 {
                socket.write_all(b"9\r\ndata: x\n\n\r\n").await.unwrap();
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            }
            socket.write_all(b"e\r\ndata: [DONE]\n\n\r\n0\r\n\r\n").await.unwrap();
        });
        let started = std::time::Instant::now();
        let response = server_forward_client().unwrap()
            .post(format!("http://{address}/v1/responses"))
            .send().await.unwrap();
        let body = response.text().await.unwrap();
        assert!(started.elapsed().as_secs() >= 190);
        assert_eq!(body.matches("data: x").count(), 19);
        assert!(body.ends_with("data: [DONE]\n\n"));
        sender.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "180 second idle timeout acceptance test"]
    async fn server_forward_stream_times_out_when_idle() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let sender = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            socket.read(&mut request).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n9\r\ndata: x\n\n\r\n").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(200)).await;
        });
        let mut response = server_forward_client().unwrap()
            .post(format!("http://{address}/v1/responses"))
            .send().await.unwrap();
        assert!(response.chunk().await.unwrap().is_some());
        let started = std::time::Instant::now();
        let err = response.chunk().await.unwrap_err();
        assert!(err.is_timeout(), "{err:?}");
        assert!((179..190).contains(&started.elapsed().as_secs()));
        sender.abort();
    }

    #[test]
    fn websocket_identity_is_bound_to_handshake_token_even_after_current_changes() {
        let mut store = AccountStore::default();
        let old = store.add_account("old".into(), serde_json::json!({"tokens":{"access_token":"eyJ.old"}}), None);
        let new = store.add_account("new".into(), serde_json::json!({"tokens":{"access_token":"eyJ.new"}}), None);
        store.current = Some(new.id.clone());
        assert_eq!(account_id_for_token_in_store(&store, "eyJ.old"), Some(old.id.clone()));
        assert!(!socket_may_publish_quota(store.current.as_deref(), Some(&old.id)));
        assert!(socket_may_publish_quota(store.current.as_deref(), Some(&new.id)));
        assert!(account_id_for_token_in_store(&store, "unknown").is_none());
        assert!(!socket_may_publish_quota(None, None));
    }

    #[test]
    fn image_usage_merge_takes_newer_observation_and_rebuilds_estimate() {
        let mut remote = serde_json::json!({"used_percent": 40.0, "usage_observed_at": 100,
            "estimated_window_images": 200, "estimated_remaining_images": 120, "generated_24h": 3});
        let local = serde_json::json!({"used_percent": 75.0, "usage_observed_at": 200, "usage_fresh": true});
        merge_image_usage(remote.as_object_mut().unwrap(), local.as_object().unwrap());
        assert_eq!(remote["used_percent"], 75.0);
        assert_eq!(remote["usage_fresh"], true);
        assert_eq!(remote["estimated_window_images"], 200);
        assert_eq!(remote["estimated_remaining_images"], 50);
        let older = serde_json::json!({"used_percent": 10.0, "usage_observed_at": 50});
        merge_image_usage(remote.as_object_mut().unwrap(), older.as_object().unwrap());
        assert_eq!(remote["used_percent"], 75.0);
    }

    #[test]
    fn exhausted_desktop_recovers_without_an_inference_request_or_threshold() {
        let mut store = AccountStore::default();
        let mut ids = Vec::new();
        for (name, primary, weekly) in [("empty-plus", 1.0, 0.0), ("ready-team", 47.0, 100.0)] {
            let account = store.add_account(name.into(), serde_json::json!({
                "tokens": {"access_token": format!("eyJ.test.{name}")}
            }), None);
            let id = account.id.clone();
            let entry = store.accounts.get_mut(&id).unwrap();
            entry.kind = AccountKind::ChatgptOauth;
            entry.cached_quota = Some(serde_json::from_value(serde_json::json!({
                "five_hour_left": primary, "weekly_left": weekly,
                "five_hour_reset": "later", "weekly_reset": "later",
                "five_hour_reset_at": null, "weekly_reset_at": null,
                "plan_type": if name == "empty-plus" { "plus" } else { "team" },
                "updated_at": Utc::now()
            })).unwrap());
            ids.push(id);
        }
        store.current = Some(ids[0].clone());
        store.settings.proxy_threshold_5h = 0;
        store.settings.proxy_threshold_weekly = 0;
        // A newly added account is not eligible until text rotation is enabled.
        store.accounts.get_mut(&ids[1]).unwrap().text_auto_switch_enabled = false;
        assert!(exhausted_current_candidate(&store).is_none());
        store.accounts.get_mut(&ids[1]).unwrap().text_auto_switch_enabled = true;
        assert_eq!(exhausted_current_candidate(&store), Some((ids[0].clone(), ids[1].clone())));
        // The only healthy replacement may be the protected phone anchor.
        store.accounts.get_mut(&ids[1]).unwrap().is_session_anchor = true;
        assert!(store.settings.protect_session_anchor);
        assert_eq!(exhausted_current_candidate(&store), Some((ids[0].clone(), ids[1].clone())));
        // Never fabricate availability from an unknown cache or steal a usable account.
        store.accounts.get_mut(&ids[1]).unwrap().cached_quota = None;
        assert!(exhausted_current_candidate(&store).is_none());
        store.accounts.get_mut(&ids[0]).unwrap().cached_quota.as_mut().unwrap().weekly_left = 50.0;
        assert!(exhausted_current_candidate(&store).is_none());
    }

    #[tokio::test]
    async fn cancelled_quota_switch_releases_serialization() {
        let switching = Arc::new(AtomicBool::new(false));
        let task_flag = switching.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = SwitchGuard::try_acquire(&task_flag).unwrap();
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        assert!(SwitchGuard::try_acquire(&switching).is_none());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let replacement = SwitchGuard::try_acquire(&switching);
        assert!(replacement.is_some(), "disconnect must not strand all later switches");
        drop(replacement);
        assert!(!switching.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn concurrent_quota_request_waits_for_switch_not_just_500ms() {
        let switching = Arc::new(AtomicBool::new(false));
        let owner_flag = switching.clone();
        let (started, ready) = tokio::sync::oneshot::channel();
        let owner = tokio::spawn(async move {
            let _guard = SwitchGuard::try_acquire(&owner_flag).unwrap();
            started.send(()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(650)).await;
        });
        ready.await.unwrap();
        assert!(!SwitchGuard::wait_until_idle(&switching, std::time::Duration::from_millis(5)).await);
        assert!(SwitchGuard::wait_until_idle(&switching, std::time::Duration::from_secs(3)).await);
        owner.await.unwrap();
        assert!(SwitchGuard::try_acquire(&switching).is_some());
    }

    #[test]
    fn compaction_path_detection_ignores_query_parameters() {
        assert!(is_responses_compact_path("/v1/responses/compact"));
        assert!(is_responses_compact_path(
            "/v1/responses/compact?model=gpt-5.5"
        ));
        assert!(!is_responses_compact_path("/v1/responses"));
    }

    #[test]
    fn chat_relay_compaction_is_retryable_not_a_fake_completion() {
        let response = relay_compaction_unavailable_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn provider_ws_hint_supplies_omitted_model_without_overriding_explicit_model() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            "x-codex-routing-hint",
            "model=relay-current:k3".parse().unwrap(),
        );
        let hint = routing_hint_model(&headers).unwrap();
        assert!(crate::relay_catalog::is_relay_model_slug(&hint));
        let body = model_ws_body(r#"{"type":"response.create","input":"hi"}"#, Some(&hint))
            .unwrap()
            .unwrap();
        assert_eq!(body["model"], "relay-current:k3");
        let body = model_ws_body(
            r#"{"type":"response.create","response":{"model":"gpt-5.5","input":"hi"}}"#,
            Some(&hint),
        )
        .unwrap()
        .unwrap();
        assert_eq!(body["model"], "gpt-5.5");
        assert!(model_ws_body(r#"{"type":"response.append","input":[]}"#, Some(&hint)).is_err());
        assert!(model_ws_body(r#"{"type":"session.update"}"#, Some(&hint))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_rotated_token_keeps_its_accounts_exit_node() {
        use base64::Engine as _;
        let jwt = |email: &str, sig: &str| {
            let payload = serde_json::json!({"https://api.openai.com/profile": {"email": email}});
            let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
            format!("eyJhbGciOiJub25lIn0.{b64}.{sig}")
        };
        let mut store = AccountStore::default();
        for (id, email, node) in [("a", "a@x.com", "NodeA"), ("b", "b@x.com", "NodeB")] {
            let acc: crate::account::Account = serde_json::from_value(serde_json::json!({
                "id": id, "name": email, "kind": "chatgpt_oauth", "created_at": "2026-01-01T00:00:00Z",
                "auth_json": {"tokens": {"access_token": jwt(email, "new")}}, "proxy_node": node
            }))
            .unwrap();
            store.accounts.insert(id.into(), acc);
        }
        assert_eq!(account_id_for_token_in_store(&store, &jwt("b@x.com", "old")), None);
        assert_eq!(egress_account_id_in_store(&store, &jwt("b@x.com", "old")).as_deref(), Some("b"));
        assert_eq!(egress_account_id_in_store(&store, &jwt("a@x.com", "new")).as_deref(), Some("a"));
        assert_eq!(egress_account_id_in_store(&store, &jwt("c@x.com", "old")), None);
    }

    #[test]
    fn reserve_routing_hint_is_recognized_before_first_websocket_frame() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert("x-codex-routing-hint", "model=gpt-reserve".parse().unwrap());
        let hint = routing_hint_model(&headers).unwrap();
        assert!(hint.eq_ignore_ascii_case("gpt-reserve"));
    }

    #[test]
    fn prewarm_only_targets_enabled_client_current_google_account() {
        let mut store = AccountStore::default();
        store.settings.remote_mode = "client".into();
        store.settings.proxy_enabled = true;
        let google = store.add_antigravity_account("google".into(), serde_json::json!({}), None);
        assert_eq!(google_prewarm_target(&store, None), Some(google.id.clone()));
        assert!(google_prewarm_target(&store, Some("old-selection")).is_none());
        store.settings.proxy_enabled = false;
        assert!(google_prewarm_target(&store, None).is_none());
        store.settings.proxy_enabled = true;
        store.settings.remote_mode = "server".into();
        assert!(google_prewarm_target(&store, None).is_none());
        store.settings.remote_mode = "client".into();
        store.accounts.get_mut(&google.id).unwrap().is_banned = true;
        assert!(google_prewarm_target(&store, None).is_none());
        store.accounts.get_mut(&google.id).unwrap().is_banned = false;
        store.accounts.get_mut(&google.id).unwrap().kind = AccountKind::ChatgptOauth;
        assert!(google_prewarm_target(&store, None).is_none());
    }

    #[test]
    fn google_catalog_and_routes_follow_each_accounts_live_models() {
        let mut store = AccountStore::default();
        store.settings.remote_mode = "client".into();
        let quota =
            serde_json::json!({"remaining_fraction":0.9,"reset_time":null,"updated_at":"now"});
        let first = store.add_antigravity_account(
            "first".into(),
            serde_json::json!({
                "project_id":"p", "model_quotas":{"gemini-3.8-flash-high":quota.clone()}
            }),
            None,
        );
        let second = store.add_antigravity_account(
            "second".into(),
            serde_json::json!({
                "project_id":"p", "model_quotas":{"claude-sonnet-4-6":quota}
            }),
            None,
        );
        let codex_current = store.current.clone();
        assert_eq!(antigravity_models_from_store(&store).len(), 2);
        let routes = antigravity_routes_from_store(&store, "claude-sonnet-4-6");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].account_id, second.id);
        store.accounts.get_mut(&second.id).unwrap().is_logged_out = true;
        let catalog = antigravity_models_from_store(&store);
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].id, "gemini-3.8-flash-high");
        store.accounts.get_mut(&first.id).unwrap().auth_json["model_quotas"] =
            serde_json::json!({});
        assert!(antigravity_models_from_store(&store).is_empty());
        assert_eq!(store.current, codex_current);
    }

    #[test]
    fn google_manual_account_wins_until_that_model_is_exhausted() {
        let mut store = AccountStore::default();
        store.settings.remote_mode = "client".into();
        let first = store.add_antigravity_account(
            "first".into(),
            serde_json::json!({"project_id":"p"}),
            None,
        );
        let second = store.add_antigravity_account(
            "second".into(),
            serde_json::json!({"project_id":"p"}),
            None,
        );
        let codex_current = store.current.clone();
        store.switch_antigravity_to(&second.id).unwrap();
        let routes = antigravity_routes_from_store(&store, "gemini-3.7-flash-high");
        assert_eq!(routes[0].account_id, second.id);
        crate::antigravity::quota::mark_model_exhausted(
            &mut store.accounts.get_mut(&second.id).unwrap().auth_json,
            "gemini-3.7-flash-high",
        );
        store.accounts.get_mut(&second.id).unwrap().auth_json["model_quotas"]["gemini-pro-agent"] =
            serde_json::json!({"remaining_fraction":0.9,"reset_time":null,"updated_at":"now"});
        assert_eq!(
            antigravity_routes_from_store(&store, "gemini-3.7-flash-high")[0].account_id,
            first.id
        );
        assert_eq!(
            antigravity_routes_from_store(&store, "gemini-pro-agent")[0].account_id,
            second.id
        );
        assert_eq!(store.current, codex_current);
    }

    #[test]
    fn antigravity_catalog_never_inherits_template_retirement() {
        let template = serde_json::json!({
            "slug": "retired-native-model",
            "upgrade": {
                "model": "gpt-5.6-luna",
                "retirement_at": "2026-08-31T19:00:00Z"
            },
            "retirement_at": "2026-08-31T19:00:00Z",
            "supported_in_api": true,
            "base_instructions": "You are Codex, an agent based on GPT-5. Keep helping.",
            "model_messages": {
                "instructions_template": "You are Codex, an agent based on GPT-5. {{ personality }}"
            }
        });
        let entry = antigravity_codex_catalog_entry(
            &crate::antigravity::models::model_for_id("gemini-3.7-flash-high").unwrap(),
            Some(&template),
        );
        assert_eq!(entry["slug"], "gemini-3.7-flash-high");
        assert!(entry["upgrade"].is_null());
        assert!(entry["retirement_at"].is_null());
        assert_eq!(entry["prefer_websockets"], true);
        assert_eq!(entry["supports_websockets"], true);
        assert_eq!(entry["base_instructions"], "");
        assert_eq!(entry["model_messages"]["instructions_template"], "");
        assert!(template["base_instructions"]
            .as_str()
            .unwrap()
            .contains("based on GPT-5"));
    }

    #[test]
    fn websocket_model_detection_accepts_desktop_nested_response_shape() {
        let top_level = tungstenite::Message::Text(
            serde_json::json!({
                "type": "response.create",
                "model": "gemini-3.7-flash-high"
            })
            .to_string()
            .into(),
        );
        let nested = tungstenite::Message::Text(
            serde_json::json!({
                "type": "response.create",
                "response": {"model": "gemini-3.7-flash-high"}
            })
            .to_string()
            .into(),
        );
        let prewarm = tungstenite::Message::Text(
            serde_json::json!({"type": "session.update"})
                .to_string()
                .into(),
        );
        assert_eq!(
            ws_message_model(&top_level).as_deref(),
            Some("gemini-3.7-flash-high")
        );
        assert_eq!(
            ws_message_model(&nested).as_deref(),
            Some("gemini-3.7-flash-high")
        );
        assert_eq!(ws_message_model(&prewarm), None);
    }

    #[test]
    fn routing_detects_model_inside_zstd_desktop_request() {
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": "gemini-3.7-flash-high",
            "input": "hello"
        }))
        .unwrap();
        let compressed = zstd::encode_all(raw.as_slice(), 1).unwrap();
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::CONTENT_ENCODING,
            HeaderValue::from_static("zstd"),
        );
        let decoded = decode_request_body_for_routing(&headers, &Bytes::from(compressed)).unwrap();
        assert_eq!(
            request_model(&decoded).as_deref(),
            Some("gemini-3.7-flash-high")
        );
    }

    #[test]
    fn routing_detects_model_inside_gzip_desktop_request() {
        use std::io::Write;
        let raw = serde_json::to_vec(&serde_json::json!({
            "model": "gemini-3.7-flash-high",
            "input": "hello"
        }))
        .unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&raw).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::CONTENT_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        let decoded = decode_request_body_for_routing(&headers, &Bytes::from(compressed)).unwrap();
        assert_eq!(
            request_model(&decoded).as_deref(),
            Some("gemini-3.7-flash-high")
        );
    }

    #[test]
    fn antigravity_sse_parser_handles_crlf_and_multiple_data_lines() {
        let mut buffer = b"event: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\nrest".to_vec();
        assert_eq!(pop_sse_data(&mut buffer), Some(b"{\"a\":\n1}".to_vec()));
        assert_eq!(buffer, b"rest");
        let mut buffer = b": heartbeat\n\ndata: {\"ok\":true}\n\n".to_vec();
        assert_eq!(pop_sse_data(&mut buffer), Some(b"{\"ok\":true}".to_vec()));
    }

    /// 只有 Worker 的 follow-current 请求才允许被换号。
    ///
    /// 3022 之前这个函数不存在，429 在 chat/completions 入站是完全无人处理的：
    /// `/v1/responses` 会一路切到健康号，这条路直接把限额原样透回，四张已通过
    /// 验收的场景图跟着整个 attempt 一起作废。
    #[test]
    fn only_follow_current_may_switch_accounts_on_429() {
        assert_eq!(quota_switch_budget(ChatInboundPick::FollowCurrent), 2);
        // glance 的 Spark 通道和用户点名的硬路由都必须拿到它们选中的那个号。
        assert_eq!(quota_switch_budget(ChatInboundPick::SparkPro), 0);
        assert_eq!(quota_switch_budget(ChatInboundPick::HardRoute), 0);
    }

    /// 只带 Worker 标记的 header map。
    fn worker_headers() -> hyper::HeaderMap {
        let mut h = hyper::HeaderMap::new();
        h.insert(
            HeaderName::from_static(WORKER_FOLLOW_CURRENT_HEADER),
            HeaderValue::from_static("1"),
        );
        h
    }

    #[test]
    fn worker_marked_chat_inbound_uses_current_not_the_pro_account() {
        // Worker 请求永远用 current —— 即使存在一个 plan=pro 的号，而 current 不是它。
        let picked = decide_chat_inbound_pick(
            wants_worker_current(&worker_headers()),
            None,
            Some("current-account"),
            Some("pro-account"),
            true,
        );
        assert_eq!(
            picked,
            Some((
                "current-account".to_string(),
                ChatInboundPick::FollowCurrent
            ))
        );
    }

    #[test]
    fn unmarked_chat_inbound_uses_the_pro_account_only_for_pro_models() {
        // glance 的 Spark（Pro 专属）不带标记 → 仍然走 pro 扫描。
        let picked =
            decide_chat_inbound_pick(false, None, Some("current-account"), Some("pro-account"), true);
        assert_eq!(
            picked,
            Some(("pro-account".to_string(), ChatInboundPick::SparkPro))
        );
        // 普通模型不再钉在第一个 Pro 号上：走账号池 current（可 429 切号）。
        let picked =
            decide_chat_inbound_pick(false, None, Some("current-account"), Some("pro-account"), false);
        assert_eq!(
            picked,
            Some(("current-account".to_string(), ChatInboundPick::PoolCurrent))
        );
        assert_eq!(quota_switch_budget(ChatInboundPick::PoolCurrent), 2);
        // 没有 current 时普通模型仍可退回 Pro 号，而不是直接 503。
        assert_eq!(
            decide_chat_inbound_pick(false, None, None, Some("pro-account"), false),
            Some(("pro-account".to_string(), ChatInboundPick::SparkPro))
        );
    }

    #[test]
    fn only_spark_requires_the_pro_scan() {
        assert!(chat_model_requires_pro("gpt-5.3-codex-spark"));
        for model in ["gpt-6-luna", "gpt-6.1-sol", "gpt-5.6-luna", ""] {
            assert!(!chat_model_requires_pro(model), "{model}");
        }
    }

    #[test]
    fn worker_marker_is_never_inferred_from_user_agent_or_model() {
        // 关键守卫：即使 UA 是 Harness、模型是 Worker 在用的那个，只要没有显式
        // 标记 header 就不算 Worker 请求。禁止任何模糊判断。
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            hyper::header::USER_AGENT,
            HeaderValue::from_static(
                "deepseek-harness/0.1.2 (+https://github.com/deepseek-ai/deepseek-harness)",
            ),
        );
        headers.insert(
            HeaderName::from_static("x-worker-id"),
            HeaderValue::from_static("pi-prompt-gate"),
        );
        assert!(!wants_worker_current(&headers));
        assert_eq!(
            decide_chat_inbound_pick(
                wants_worker_current(&headers),
                None,
                Some("current-account"),
                Some("pro-account"),
                true,
            ),
            Some(("pro-account".to_string(), ChatInboundPick::SparkPro))
        );

        // 模型名只决定是否需要 Pro 号，从不被当成 Worker 标记：这里用同一个
        // Pro 专属模型证明 Worker 与否的差异只来自 header。
        assert!(wants_worker_current(&worker_headers()));
    }

    #[test]
    fn worker_marker_value_must_be_exactly_one() {
        for bad in ["", "0", "true", "yes", "11"] {
            let mut h = hyper::HeaderMap::new();
            h.insert(
                HeaderName::from_static(WORKER_FOLLOW_CURRENT_HEADER),
                HeaderValue::from_str(bad).unwrap(),
            );
            assert!(!wants_worker_current(&h), "value {:?} 不应被当成标记", bad);
        }
        // 前后空白是传输噪声，不是另一个值。
        let mut h = hyper::HeaderMap::new();
        h.insert(
            HeaderName::from_static(WORKER_FOLLOW_CURRENT_HEADER),
            HeaderValue::from_static(" 1 "),
        );
        assert!(wants_worker_current(&h));
    }

    #[test]
    fn manual_hard_route_still_wins_for_worker_requests() {
        // 手动硬路由仍然可用，且优先于 current。
        let picked = decide_chat_inbound_pick(
            true,
            Some("hard-routed-account"),
            Some("current-account"),
            Some("pro-account"),
            false,
        );
        assert_eq!(
            picked,
            Some((
                "hard-routed-account".to_string(),
                ChatInboundPick::HardRoute
            ))
        );
    }

    #[test]
    fn worker_request_falls_back_to_pro_only_when_there_is_no_current() {
        // current 缺失（首次启动、账号被清空）时不应直接 503：还有 pro 号就用它。
        assert_eq!(
            decide_chat_inbound_pick(true, None, None, Some("pro-account"), false),
            Some(("pro-account".to_string(), ChatInboundPick::SparkPro))
        );
        // 两个都没有才是真的无号可用。
        assert_eq!(decide_chat_inbound_pick(true, None, None, None, false), None);
    }

    #[test]
    fn only_follow_current_is_allowed_to_refresh_on_401() {
        // 401 时只有 FollowCurrent 分支能刷新（刷的就是它自己用的号）；
        // pro 扫描出来的号和硬路由号都不能触发刷 current，否则就是刷错账号。
        assert_eq!(
            matches!(
                ChatInboundPick::FollowCurrent,
                ChatInboundPick::FollowCurrent
            ) as u32,
            1
        );
        assert_eq!(
            matches!(ChatInboundPick::SparkPro, ChatInboundPick::FollowCurrent) as u32,
            0
        );
        assert_eq!(
            matches!(ChatInboundPick::HardRoute, ChatInboundPick::FollowCurrent) as u32,
            0
        );
    }

    #[test]
    fn empty_response_diagnostics_summarize_events_and_redact_tail() {
        let raw = "event: response.created\ndata: {}\n\nevent: response.in_progress\ndata: {}\n\nevent: response.in_progress\ndata: {\"t\":\"Bearer abc.def\"}\n";
        assert_eq!(upstream_event_summary(raw), "response.createdx1,response.in_progressx2");
        let tail = upstream_tail(raw, "");
        assert!(tail.ends_with("}\n"));
        assert!(!tail.contains("abc.def"));
        assert!(upstream_tail(&"é".repeat(700), "").chars().count() == 600);
    }

    #[test]
    fn empty_response_diagnostics_extract_error_events() {
        let raw = concat!(
            "event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"sequence_number\":3,\"error\":{\"type\":\"invalid_request_error\",\"code\":\"image_too_large\",\"message\":\"bad Bearer abc.def\",\"param\":\"input\"}}\n\n",
            "event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\"message\":\"overloaded\"}\n\n",
            "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"boom\"},\"incomplete_details\":null,\"tools\":[]}}\n\n",
        );
        let errs = upstream_error_events(raw, "");
        assert_eq!(errs.len(), 3);
        assert_eq!(errs[0]["event"], "error");
        assert_eq!(errs[0]["code"], "image_too_large");
        assert_eq!(errs[0]["type"], "invalid_request_error");
        assert_eq!(errs[0]["param"], "input");
        assert!(!errs[0]["message"].as_str().unwrap().contains("abc.def"));
        assert_eq!(errs[1]["code"], "server_error");
        assert_eq!(errs[1]["message"], "overloaded");
        assert_eq!(errs[2]["event"], "response.failed");
        assert_eq!(errs[2]["status"], "failed");
        assert_eq!(errs[2]["message"], "boom");
        assert!(upstream_error_events("event: response.created\ndata: {}\n", "").is_empty());
    }

    #[test]
    fn worker_marker_never_reaches_the_upstream() {
        // 标记是纯本地路由 key。chat 入站自己从零构造出站 header，但 responses
        // 路径共用 build_upstream_headers —— 这里锁住它也不会把标记透传出去。
        let mut inbound = hyper::HeaderMap::new();
        inbound.insert(
            HeaderName::from_static(WORKER_FOLLOW_CURRENT_HEADER),
            HeaderValue::from_static("1"),
        );
        let outbound = build_upstream_headers(&inbound, "chatgpt.com");
        assert!(outbound.get(WORKER_FOLLOW_CURRENT_HEADER).is_none());
    }

    fn worker_turn_headers(session_id: &str) -> hyper::HeaderMap {
        let mut headers = worker_headers();
        headers.insert(
            HeaderName::from_static("session-id"),
            HeaderValue::from_str(session_id).unwrap(),
        );
        headers
    }

    #[test]
    fn worker_turn_state_is_stored_then_injected_for_the_same_key() {
        let monitor = TurnStateMonitor::new();
        let inbound = worker_turn_headers("worker-a");
        let cache_key = replayable_worker_turn_state_key(&inbound);
        assert_eq!(cache_key.as_deref(), Some("worker-a"));

        let mut first = build_upstream_headers(&inbound, "chatgpt.com");
        inject_cached_turn_state(&mut first, &monitor, cache_key.as_deref(), "account-a");
        assert!(first.get(TURN_STATE_HEADER).is_none());

        monitor.remember("worker-a", "account-a", "state-a");
        let mut continuation = build_upstream_headers(&inbound, "chatgpt.com");
        inject_cached_turn_state(
            &mut continuation,
            &monitor,
            cache_key.as_deref(),
            "account-a",
        );
        assert_eq!(
            continuation
                .get(TURN_STATE_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("state-a")
        );
    }

    #[test]
    fn downstream_turn_state_is_never_overwritten_or_retained() {
        let monitor = TurnStateMonitor::new();
        monitor.remember("worker-a", "account-a", "cached-state");
        let mut inbound = worker_turn_headers("worker-a");
        inbound.insert(
            HeaderName::from_static(TURN_STATE_HEADER),
            HeaderValue::from_static("downstream-state"),
        );
        assert_eq!(replayable_worker_turn_state_key(&inbound), None);

        let mut outbound = build_upstream_headers(&inbound, "chatgpt.com");
        inject_cached_turn_state(&mut outbound, &monitor, None, "account-a");
        assert_eq!(
            outbound
                .get(TURN_STATE_HEADER)
                .and_then(|value| value.to_str().ok()),
            Some("downstream-state")
        );
        assert_eq!(
            monitor.lookup("worker-a", "account-a").as_deref(),
            Some("cached-state")
        );
    }

    #[test]
    fn worker_turn_state_does_not_cross_keys_or_plain_codex_traffic() {
        let monitor = TurnStateMonitor::new();
        monitor.remember("worker-a", "account-a", "state-a");

        let new_worker = worker_turn_headers("worker-b");
        let mut new_worker_outbound = build_upstream_headers(&new_worker, "chatgpt.com");
        let new_key = replayable_worker_turn_state_key(&new_worker);
        inject_cached_turn_state(
            &mut new_worker_outbound,
            &monitor,
            new_key.as_deref(),
            "account-a",
        );
        assert!(new_worker_outbound.get(TURN_STATE_HEADER).is_none());

        let mut plain = hyper::HeaderMap::new();
        plain.insert(
            HeaderName::from_static("session-id"),
            HeaderValue::from_static("worker-a"),
        );
        assert_eq!(replayable_worker_turn_state_key(&plain), None);
    }

    #[test]
    fn worker_turn_state_key_prefers_session_then_thread_then_route() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(
            HeaderName::from_static(WORKER_ROUTE_HEADER),
            HeaderValue::from_static("route-a"),
        );
        assert_eq!(worker_turn_state_cache_key(&headers).as_deref(), Some("route-a"));

        headers.insert(
            HeaderName::from_static("thread-id"),
            HeaderValue::from_static("thread-a"),
        );
        assert_eq!(
            worker_turn_state_cache_key(&headers).as_deref(),
            Some("thread-a")
        );

        headers.insert(
            HeaderName::from_static("session-id"),
            HeaderValue::from_static("session-a"),
        );
        assert_eq!(
            worker_turn_state_cache_key(&headers).as_deref(),
            Some("session-a")
        );
    }

    #[test]
    fn account_switch_still_strips_turn_state() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_static(TURN_STATE_HEADER),
            reqwest::header::HeaderValue::from_static("state-a"),
        );
        let switched = headers_without_turn_state(&headers);
        assert!(switched.get(TURN_STATE_HEADER).is_none());
    }

    #[test]
    fn pi_sdk_marker_is_consumed_locally() {
        let mut inbound = hyper::HeaderMap::new();
        inbound.insert(
            HeaderName::from_static("x-pi-agent-sdk"),
            HeaderValue::from_static("1"),
        );
        let outbound = build_upstream_headers(&inbound, "chatgpt.com");
        assert!(outbound.get("x-pi-agent-sdk").is_none());
    }

    #[test]
    fn upstream_headers_strip_desktop_chatgpt_identity() {
        let mut inbound = hyper::HeaderMap::new();
        inbound.insert(
            HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
            HeaderValue::from_static("team-workspace-from-desktop"),
        );
        inbound.insert(
            hyper::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer desktop-token"),
        );

        let outbound = build_upstream_headers(&inbound, "chatgpt.com");
        assert!(outbound.get(CHATGPT_ACCOUNT_ID_HEADER).is_none());
        assert!(outbound.get(reqwest::header::AUTHORIZATION).is_none());
    }

    #[test]
    fn reqwest_identity_replaces_stale_workspace_atomically() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
            reqwest::header::HeaderValue::from_static("stale-team-workspace"),
        );

        bind_reqwest_upstream_identity(
            &mut headers,
            "selected-personal-token",
            Some("selected-personal-workspace"),
        );

        assert_eq!(
            headers
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer selected-personal-token")
        );
        assert_eq!(
            headers
                .get(CHATGPT_ACCOUNT_ID_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("selected-personal-workspace")
        );
    }

    #[test]
    fn non_chatgpt_identity_removes_stale_workspace() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
            reqwest::header::HeaderValue::from_static("stale-team-workspace"),
        );

        bind_reqwest_upstream_identity(&mut headers, "sk-relay-token", None);

        assert!(headers.get(CHATGPT_ACCOUNT_ID_HEADER).is_none());
        assert_eq!(
            headers
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer sk-relay-token")
        );
    }

    #[test]
    fn websocket_identity_replaces_stale_workspace_atomically() {
        let mut headers = tungstenite::http::HeaderMap::new();
        headers.insert(
            HeaderName::from_static(CHATGPT_ACCOUNT_ID_HEADER),
            HeaderValue::from_static("stale-team-workspace"),
        );

        bind_websocket_upstream_identity(
            &mut headers,
            "selected-personal-token",
            Some("selected-personal-workspace"),
        );

        assert_eq!(
            headers
                .get(hyper::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer selected-personal-token")
        );
        assert_eq!(
            headers
                .get(CHATGPT_ACCOUNT_ID_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("selected-personal-workspace")
        );
    }

    #[test]
    fn upstream_chatgpt_strips_v1_prefix() {
        let (url, host) = get_upstream(true, None, "/v1/responses");
        assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");
        assert_eq!(host, "chatgpt.com");
    }

    #[test]
    fn upstream_openai_keeps_v1_path() {
        let (url, host) = get_upstream(false, None, "/v1/chat/completions");
        assert_eq!(url, "https://api.openai.com/v1/chat/completions");
        assert_eq!(host, "api.openai.com");
    }

    #[test]
    fn upstream_relay_uses_base_url_with_full_path() {
        let (url, host) = get_upstream(false, Some("https://unity2.ai"), "/v1/chat/completions");
        assert_eq!(url, "https://unity2.ai/v1/chat/completions");
        assert_eq!(host, "unity2.ai");
    }

    #[test]
    fn upstream_relay_strips_trailing_slash_on_base_url() {
        let (url, host) = get_upstream(false, Some("https://unity2.ai/"), "/v1/responses");
        assert_eq!(url, "https://unity2.ai/v1/responses");
        assert_eq!(host, "unity2.ai");
    }

    #[test]
    fn upstream_relay_with_port_extracts_host_only() {
        let (url, host) =
            get_upstream(false, Some("http://127.0.0.1:9080"), "/v1/chat/completions");
        assert_eq!(url, "http://127.0.0.1:9080/v1/chat/completions");
        assert_eq!(host, "127.0.0.1");
    }

    #[test]
    fn upstream_chatgpt_takes_precedence_over_relay_url() {
        // 防呆：is_chatgpt=true 时 relay_base_url 应该被忽略（理论上不会同时设置，但要稳）
        let (url, host) = get_upstream(true, Some("https://unity2.ai"), "/v1/responses");
        assert_eq!(url, "https://chatgpt.com/backend-api/codex/responses");
        assert_eq!(host, "chatgpt.com");
    }

    #[test]
    fn chatgpt_responses_drops_unsupported_pi_transport_hints() {
        let body = Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "model": "gpt-5.4-mini",
                "input": [{
                    "role": "user",
                    "content": [{
                        "type": "input_image",
                        "image_url": "data:image/png;base64,AA==",
                        "detail": "auto"
                    }]
                }],
                "stream": true,
                "store": false,
                "max_output_tokens": 16000,
                "prompt_cache_key": "keep-me",
                "prompt_cache_retention": "24h",
                "prompt_cache_options": {"mode": "explicit"}
            }))
            .unwrap(),
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-pi-agent-sdk",
            reqwest::header::HeaderValue::from_static("1"),
        );
        let normalized = normalize_chatgpt_responses_body(&body, "/v1/responses", &headers);
        let value: serde_json::Value = serde_json::from_slice(&normalized).unwrap();
        assert!(value.get("max_output_tokens").is_none());
        assert!(value.get("prompt_cache_retention").is_none());
        assert!(value.get("prompt_cache_options").is_none());
        assert_eq!(value["prompt_cache_key"], "keep-me");
        assert_eq!(value["input"][0]["content"][0]["detail"], "auto");
    }

    #[test]
    fn non_responses_body_is_untouched() {
        let body = Bytes::from_static(br#"{"max_output_tokens":42}"#);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-pi-agent-sdk",
            reqwest::header::HeaderValue::from_static("1"),
        );
        assert_eq!(
            normalize_chatgpt_responses_body(&body, "/v1/chat/completions", &headers),
            body
        );
    }

    #[test]
    fn unmarked_codex_responses_body_is_byte_for_byte_untouched() {
        let body = Bytes::from_static(br#"{ "model":"gpt-5.4-mini", "max_output_tokens":16000 }"#);
        assert_eq!(
            normalize_chatgpt_responses_body(
                &body,
                "/v1/responses",
                &reqwest::header::HeaderMap::new(),
            ),
            body
        );
    }

    #[test]
    fn ws_global_overload_is_forwardable_terminal_error() {
        let msg = tungstenite::Message::Text(
            serde_json::json!({
                "type": "error",
                "error": {
                    "type": "service_unavailable_error",
                    "code": "server_is_overloaded",
                    "message": "Our servers are currently overloaded. Please try again later."
                }
            })
            .to_string()
            .into(),
        );
        assert!(detect_ws_rate_limit(&msg));
        assert!(ws_is_global_capacity_only(&msg));
    }

    #[test]
    fn ws_overload_retry_stops_after_output_or_budget() {
        let text = |kind: &str| {
            tungstenite::Message::Text(serde_json::json!({ "type": kind }).to_string().into())
        };
        let mut retry = WsOverloadRetry::default();
        assert!(retry.next_retry().is_none());

        retry.on_client_message(&text("response.create"));
        for kind in ["codex.rate_limits", "response.created", "response.in_progress", "response.metadata", "error"] {
            assert!(!retry.on_upstream_message(&text(kind)));
        }
        for secs in WS_OVERLOAD_BACKOFF_SECS {
            assert_eq!(retry.next_retry().unwrap().0.as_secs(), secs);
        }
        assert!(retry.next_retry().is_none());

        retry.on_client_message(&text("response.create"));
        assert!(retry.on_upstream_message(&text("response.output_item.added")));
        assert!(retry.next_retry().is_none());
    }

    #[test]
    fn switch_allowed_until_content_starts() {
        let text = |t: &str| tungstenite::Message::Text(format!(r#"{{"type":"{}"}}"#, t).into());
        let mut retry = WsOverloadRetry::default();
        retry.on_client_message(&text("response.create"));
        for kind in ["codex.rate_limits", "response.created", "response.in_progress", "response.output_item.added"] {
            retry.on_upstream_message(&text(kind));
        }
        assert!(!retry.content_started);
        retry.on_upstream_message(&text("response.reasoning_summary_text.delta"));
        assert!(retry.content_started);
        retry.on_client_message(&text("response.create"));
        assert!(!retry.content_started);
    }

    #[test]
    fn client_identity_rewrites_headers_body_and_os() {
        let identity = ClientIdentity {
            email_key: None,
            installation_id: Some("mini-id".into()),
            os: Some("Mac OS 15.7.4; arm64".into()),
            terminal: None,
            version: None,
            fallback_ua: Some("codex_cli_rs/0.160.0 (Mac OS 15.7.4; arm64) iTerm.app".into()),
        };
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("x-codex-installation-id", "other-id".parse().unwrap());
        h.insert(
            "x-codex-turn-metadata",
            r#"{"installation_id":"other-id","session_id":"s1"}"#.parse().unwrap(),
        );
        h.insert(
            reqwest::header::USER_AGENT,
            "codex_exec/0.160.0 (Ubuntu 22.04; x86_64) unknown (codex_exec; 0.160.0)".parse().unwrap(),
        );
        unify_client_identity_headers(&mut h, &identity);
        assert_eq!(h["x-codex-installation-id"], "mini-id");
        let meta: serde_json::Value =
            serde_json::from_str(h["x-codex-turn-metadata"].to_str().unwrap()).unwrap();
        assert_eq!(meta["installation_id"], "mini-id");
        assert_eq!(meta["session_id"], "s1");
        assert_eq!(
            h[reqwest::header::USER_AGENT],
            "codex_exec/0.160.0 (Mac OS 15.7.4; arm64) unknown (codex_exec; 0.160.0)"
        );
        let versioned = ClientIdentity { version: Some("0.173.0".into()), ..identity.clone() };
        unify_client_identity_headers(&mut h, &versioned);
        assert_eq!(
            h[reqwest::header::USER_AGENT],
            "codex_exec/0.173.0 (Mac OS 15.7.4; arm64) unknown (codex_exec; 0.173.0)"
        );
        assert!(rewrite_user_agent_version("Codex Desktop/0.171.0 (Mac OS 15.7.4; arm64)", "0.173.0").is_none());
        let body = r#"{"type":"response.create","client_metadata":{"x-codex-installation-id":"other-id"},"input":[]}"#;
        let out = unify_client_identity_body(body, &identity).unwrap();
        assert!(out.contains(r#""x-codex-installation-id":"mini-id""#));
        assert!(!out.contains("other-id"));
        assert!(unify_client_identity_body(&out, &identity).is_none());
        assert!(unify_client_identity_body(body, &ClientIdentity::default()).is_none());
    }

    #[test]
    fn turn_rate_limit_frame_is_detected() {
        let hit = tungstenite::Message::Text(
            r#"{"type":"error","error":{"type":"rate_limit_error","code":"turn_rate_limit_exceeded","message":"Codex is at capacity, please try again later"}}"#.into(),
        );
        assert!(is_turn_rate_limit(&hit));
        let failed = tungstenite::Message::Text(
            r#"{"type":"response.failed","response":{"error":{"code":"turn_rate_limit_exceeded","message":"Codex is at capacity"}}}"#.into(),
        );
        assert!(is_turn_rate_limit(&failed));
        let overload = tungstenite::Message::Text(
            r#"{"type":"error","error":{"code":"server_is_overloaded","message":"Our servers are currently overloaded."}}"#.into(),
        );
        assert!(!is_turn_rate_limit(&overload));
        let prompt_echo = tungstenite::Message::Text(
            r#"{"type":"response.output_text.delta","delta":"turn_rate_limit_exceeded"}"#.into(),
        );
        assert!(!is_turn_rate_limit(&prompt_echo));
    }

    #[test]
    fn ws_per_account_limit_is_not_global_capacity_only() {
        let msg = tungstenite::Message::Text(
            serde_json::json!({
                "type": "error",
                "error": {
                    "code": "usage_limit_reached",
                    "message": "You've hit your usage limit."
                }
            })
            .to_string()
            .into(),
        );
        assert!(detect_ws_rate_limit(&msg));
        assert!(!ws_is_global_capacity_only(&msg));
    }

    #[test]
    fn websocket_first_frame_routes_only_declared_antigravity_models() {
        let gemini = tungstenite::Message::Text(
            serde_json::json!({
                "type": "response.create",
                "model": "gemini-3.7-flash-high",
                "input": []
            })
            .to_string()
            .into(),
        );
        let gpt = tungstenite::Message::Text(
            serde_json::json!({
                "type": "response.create",
                "model": "gpt-5.6-sol",
                "input": []
            })
            .to_string()
            .into(),
        );
        let gemini_model = ws_message_model(&gemini).unwrap();
        let gpt_model = ws_message_model(&gpt).unwrap();
        assert!(crate::antigravity::models::is_public_model_id(
            &gemini_model
        ));
        assert!(!crate::antigravity::models::is_public_model_id(&gpt_model));
    }

    #[test]
    fn text_pool_all_disabled_blocks_only_when_every_chatgpt_account_opts_out() {
        let make = |id: &str, kind: &str, text_on: bool| {
            serde_json::json!({
                "id": id,
                "name": id,
                "auth_json": {"tokens": {"access_token": "eyJ.test"}},
                "created_at": chrono::Utc::now(),
                "kind": kind,
                "text_auto_switch_enabled": text_on,
                "image_auto_switch_enabled": true
            })
        };
        let mut store: AccountStore = serde_json::from_value(serde_json::json!({
            "accounts": {
                "a": make("a", "chatgpt_oauth", false),
                "b": make("b", "chatgpt_oauth", false),
                "relay": make("relay", "relay", true)
            },
            "current": "a",
            "version": 1
        }))
        .unwrap();
        assert!(text_pool_all_disabled(&store));

        // Active Relay account is not blocked by ChatGPT text_auto_switch_enabled.
        store.current = Some("relay".to_string());
        assert!(!text_pool_all_disabled(&store));

        // Turning on even one ChatGPT account allows text requests again.
        store.current = Some("a".to_string());
        store.accounts.get_mut("b").unwrap().text_auto_switch_enabled = true;
        assert!(!text_pool_all_disabled(&store));
    }

    #[test]
    fn silent_empty_sse_detection_and_auto_disable_text_rotation() {
        let created_only = b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n";
        let with_completed = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\"}\n\n";
        let with_error = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: error\ndata: {\"type\":\"error\",\"code\":\"server_is_overloaded\"}\n\n";
        let with_capacity = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: error\ndata: {\"type\":\"error\",\"message\":\"Selected model is at capacity. Please try a different model.\"}\n\n";
        let with_delta = b"event: response.created\ndata: {\"type\":\"response.created\"}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
        assert!(is_silent_empty_sse_response(created_only));
        assert!(!is_silent_empty_sse_response(with_completed));
        assert!(!is_silent_empty_sse_response(with_error));
        assert!(!is_silent_empty_sse_response(with_capacity));
        assert!(!is_silent_empty_sse_response(with_delta));
        assert!(is_sse_server_overloaded(with_error));
        assert!(is_sse_server_overloaded(with_capacity));
        assert!(!is_sse_server_overloaded(with_completed));

        let store: AccountStore = serde_json::from_value(serde_json::json!({
            "accounts": {
                "a": {
                    "id": "a",
                    "name": "a@example.com",
                    "auth_json": {"tokens": {"access_token": "eyJ.test"}},
                    "created_at": chrono::Utc::now(),
                    "kind": "chatgpt_oauth",
                    "text_auto_switch_enabled": true,
                    "image_auto_switch_enabled": true
                }
            },
            "current": "a",
            "version": 1
        }))
        .unwrap();
        let store = Arc::new(Mutex::new(store));

        // 1st server_is_overloaded: records streak without stamping us_cr (caller cools down & switches away).
        assert!(!record_text_risk_signal(&store, None, "a", RiskSignalKind::ServerOverloaded));
        {
            let s = store.lock().unwrap();
            assert_eq!(s.accounts["a"].empty_response_streak, 1);
            assert!(s.accounts["a"].routing_override.is_none());
            assert!(s.accounts["a"].text_auto_switch_enabled);
        }

        // 2nd consecutive server_is_overloaded: records streak & cools down, but NEVER auto-disables text rotation.
        assert!(!record_text_risk_signal(&store, None, "a", RiskSignalKind::ServerOverloaded));
        {
            let s = store.lock().unwrap();
            assert_eq!(s.accounts["a"].empty_response_streak, 2);
            assert!(s.accounts["a"].routing_override.is_none());
            assert!(s.accounts["a"].text_auto_switch_enabled);
            assert_eq!(s.accounts["a"].routing_prefs_revision, 0);
        }

        // Subsequent normal completion clears the error streak without auto-stamping us_cr.
        clear_text_empty_response(&store, None, "a");
        {
            let s = store.lock().unwrap();
            assert_eq!(s.accounts["a"].empty_response_streak, 0);
            assert!(s.accounts["a"].last_empty_response_at.is_none());
            assert!(s.accounts["a"].routing_override.is_none());
        }

        // Legacy pre-flagged account (streak >= 2, routing_override = None) must NOT auto-promote us_cr.
        {
            let mut s = store.lock().unwrap();
            let acc = s.accounts.get_mut("a").unwrap();
            acc.routing_override = None;
            acc.empty_response_streak = 18;
        }
        clear_text_empty_response(&store, None, "a");
        {
            let s = store.lock().unwrap();
            assert_eq!(s.accounts["a"].empty_response_streak, 0);
            assert!(s.accounts["a"].routing_override.is_none());
        }
    }

    #[test]
    fn proxy_node_failure_tracks_streak_and_clears_on_success_or_node_switch() {
        let mut s = AccountStore::default();
        let acc = crate::account::Account {
            id: "a".into(),
            name: "test@example.com".into(),
            auth_json: serde_json::json!({}),
            refresh_token: None,
            created_at: Utc::now(),
            last_used: None,
            notes: None,
            account_expires_at: None,
            window_priming: crate::account::WindowPrimingState::default(),
            cached_quota: None,
            keepalive: crate::account::KeepaliveState::default(),
            is_banned: false,
            is_token_invalid: false,
            is_logged_out: false,
            kind: crate::account::AccountKind::ChatgptOauth,
            relay_base_url: None,
            relay_homepage: None,
            relay_usage_preset: None,
            relay_usage_cookie: None,
            relay_usage_cache: None,
            relay_model_map: None,
            relay_model_catalog: Vec::new(),
            relay_model_fallback: None,
            relay_protocol: None,
            relay_category: None,
            is_session_anchor: false,
            text_auto_switch_enabled: true,
            image_auto_switch_enabled: true,
            routing_prefs_revision: 0,
            workspace_name: None,
            workspace_role: None,
            empty_response_streak: 0,
            last_empty_response_at: None,
            routing_override: None,
            proxy_node: None,
            proxy_error_streak: 0,
            last_proxy_error_at: None,
            last_proxy_error: None,
            image_priority: 0,
            image_max_concurrency: None,
            image_text_fallback_max_concurrency: None,
            image_text_fallback_parallel: false,
            min_weekly_left_pct: None,
            model_integrity: None,
        };
        s.accounts.insert("a".into(), acc);
        let store = Arc::new(Mutex::new(s));

        // Unbound account (proxy_node = None) is not flagged.
        record_proxy_node_failure(&store, None, "a", "TLS handshake EOF");
        assert_eq!(store.lock().unwrap().accounts["a"].proxy_error_streak, 0);

        // Bind a proxy node and record failures.
        store.lock().unwrap().accounts.get_mut("a").unwrap().proxy_node = Some("同国-英国".into());
        record_proxy_node_failure(&store, None, "a", "TLS handshake EOF");
        record_proxy_node_failure(&store, None, "a", "SOCKS5 connect error");
        {
            let guard = store.lock().unwrap();
            let a = &guard.accounts["a"];
            assert_eq!(a.proxy_error_streak, 2);
            assert!(a.last_proxy_error_at.is_some());
            assert_eq!(a.last_proxy_error.as_deref(), Some("SOCKS5 connect error"));
        }

        // Recovery clears streak & error.
        clear_proxy_node_failure(&store, None, "a");
        {
            let guard = store.lock().unwrap();
            let a = &guard.accounts["a"];
            assert_eq!(a.proxy_error_streak, 0);
            assert!(a.last_proxy_error_at.is_none());
            assert!(a.last_proxy_error.is_none());
        }

        // Switching proxy_node via AccountStore::set_proxy_node_for_account also clears it.
        record_proxy_node_failure(&store, None, "a", "connection refused");
        assert_eq!(store.lock().unwrap().accounts["a"].proxy_error_streak, 1);
        store
            .lock()
            .unwrap()
            .set_proxy_node_for_account("a", Some("Self-LA-5804-Reality".into()))
            .unwrap();
        {
            let guard = store.lock().unwrap();
            let a = &guard.accounts["a"];
            assert_eq!(a.proxy_node.as_deref(), Some("Self-LA-5804-Reality"));
            assert_eq!(a.proxy_error_streak, 0);
            assert!(a.last_proxy_error_at.is_none());
            assert!(a.last_proxy_error.is_none());
        }
    }

    #[test]
    fn private_upstream_response_headers_are_stripped() {
        for h in [
            "chatgpt-account-id",
            "ChatGPT-Organization-Id",
            "chatgpt-org-id",
            "chatgpt-project-id",
            "openai-organization",
            "openai-project",
            "x-openai-organization",
            "x-openai-project",
            "x-codex-installation-id",
            "x-codex-turn-metadata",
            "x-openai-account-routing-override",
            "Set-Cookie",
        ] {
            assert!(is_private_upstream_response_header(h), "expected private: {h}");
        }
        for safe in [
            "content-type",
            "x-codex-turn-state",
            "x-codex-primary-used-percent",
            "x-codex-plan-type",
            "x-request-id",
        ] {
            assert!(!is_private_upstream_response_header(safe), "expected safe: {safe}");
        }
    }

    #[test]
    fn build_upstream_headers_forces_identity_accept_encoding_and_preserves_content_encoding() {
        let mut inbound = hyper::HeaderMap::new();
        inbound.insert("accept-encoding", "gzip, br, zstd".parse().unwrap());
        inbound.insert("content-encoding", "zstd".parse().unwrap());
        let outbound = build_upstream_headers(&inbound, "chatgpt.com");
        assert_eq!(
            outbound.get(reqwest::header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("identity")
        );
        assert_eq!(
            outbound.get(reqwest::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("zstd")
        );
    }

    #[test]
    fn ws_overloaded_disconnect_is_not_counted_as_silent_empty() {
        assert!(should_record_ws_silent_empty(false, false, true, 5, false));
        assert!(!should_record_ws_silent_empty(false, false, true, 11, true));
        assert!(!should_record_ws_silent_empty(true, false, true, 5, false));
        assert!(!should_record_ws_silent_empty(false, true, true, 5, false));
    }

    #[test]
    fn derive_email_installation_id_is_deterministic_and_isolated_per_email() {
        let base = "c3af6e59-1111-4222-8333-444455556666";
        let a1 = derive_email_installation_id(base, "Alice@Example.com");
        let a2 = derive_email_installation_id(base, " alice@example.com ");
        let b1 = derive_email_installation_id(base, "bob@example.com");
        assert_eq!(a1, a2, "same email must produce identical installation_id");
        assert_ne!(a1, b1, "different emails must get distinct installation_ids");
        assert_ne!(a1, base, "derived id must not reuse shared server installation_id");
        assert!(uuid::Uuid::parse_str(&a1).is_ok(), "must be valid UUID: {a1}");
    }

    #[test]
    fn unify_client_identity_headers_strips_turn_metadata_workspaces() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            "x-codex-turn-metadata",
            r#"{"installation_id":"old-id","session_id":"s1","workspaces":{"/Users/xiaojian/proj":{"latest_git_commit_hash":"abc123","has_changes":true}}}"#
                .parse()
                .unwrap(),
        );
        let identity = ClientIdentity {
            installation_id: Some("new-email-id".to_string()),
            ..ClientIdentity::default()
        };
        unify_client_identity_headers(&mut h, &identity);
        let parsed: serde_json::Value = serde_json::from_str(
            h.get("x-codex-turn-metadata").unwrap().to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.get("installation_id").and_then(|v| v.as_str()), Some("new-email-id"));
        assert_eq!(parsed.get("session_id").and_then(|v| v.as_str()), Some("s1"));
        assert!(parsed.get("workspaces").is_none(), "workspaces must be stripped");

        // Cross-email session-id / thread-id / turn-metadata.session_id isolation
        let id_a = ClientIdentity {
            email_key: Some("a@example.com".into()),
            installation_id: Some("id-a".into()),
            ..ClientIdentity::default()
        };
        let id_b = ClientIdentity {
            email_key: Some("b@example.com".into()),
            installation_id: Some("id-b".into()),
            ..ClientIdentity::default()
        };
        let mut ha = reqwest::header::HeaderMap::new();
        ha.insert("session-id", "shared-sess-1".parse().unwrap());
        ha.insert("thread-id", "shared-sess-1".parse().unwrap());
        let mut hb = ha.clone();
        unify_client_identity_headers(&mut ha, &id_a);
        unify_client_identity_headers(&mut hb, &id_b);
        assert_ne!(ha["session-id"], hb["session-id"]);
        assert_ne!(ha["thread-id"], hb["thread-id"]);
        assert_ne!(ha["session-id"], "shared-sess-1");
    }
}

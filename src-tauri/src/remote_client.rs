//! Remote Mode — 本机 client 模块
//!
//! 负责向 Server 侧 HTTP API 发起请求。所有函数纯异步，返回 Result。
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::account::Account;

const AUTH_HEADER: &str = "X-Auth-Token";

#[derive(Clone,Debug,Serialize,Deserialize)]
pub struct RotationPrefs { pub text: bool, pub image: bool, pub revision: u64 }
impl RotationPrefs {
    pub fn from_account(a:&Account)->Self { Self {text:a.text_auto_switch_enabled,image:a.image_auto_switch_enabled,revision:a.routing_prefs_revision} }
    pub fn apply(&self,a:&mut Account) {
        if self.revision>=a.routing_prefs_revision {
            a.text_auto_switch_enabled=self.text;a.image_auto_switch_enabled=self.image;a.routing_prefs_revision=self.revision;
        }
    }
}
pub async fn set_rotation(base:&str,secret:&str,id:&str,pool:&str,enabled:bool)->Result<RotationPrefs,String> {
    client()?.post(format!("{}/accounts/{}/rotation",trim_url(base),id)).header(AUTH_HEADER,secret)
        .json(&serde_json::json!({"pool":pool,"enabled":enabled})).send_to(base).await.map_err(|e|e.to_string())?
        .error_for_status().map_err(|e|e.to_string())?.json().await.map_err(|e|e.to_string())
}

pub async fn fetch_image_history(base: &str, secret: &str, days: u32, account: Option<&str>) -> Result<crate::image_history::Report,String> {
    let mut url=url::Url::parse(&format!("{}/image-history",trim_url(base))).map_err(|e|e.to_string())?;
    url.query_pairs_mut().append_pair("days",&days.clamp(1,90).to_string());
    if let Some(id)=account { url.query_pairs_mut().append_pair("account_id",id); }
    // History is a read-only, potentially large response over ZeroTier. Do not
    // reuse the 2s health probe or the 10s inference-control timeout here.
    Client::builder().no_proxy().connect_timeout(Duration::from_secs(8)).timeout(Duration::from_secs(40))
        .build().map_err(|e|e.to_string())?.get(url).header(AUTH_HEADER,secret).send().await.map_err(|e|e.to_string())?
        .error_for_status().map_err(|e|e.to_string())?.json().await.map_err(|e|e.to_string())
}

pub async fn fetch_image_history_best(primary:&str,fallback:&str,secret:&str,days:u32,account:Option<&str>)->Result<crate::image_history::Report,String> {
    let primary=primary.trim();let fallback=fallback.trim();
    if primary.is_empty() { return fetch_image_history(fallback,secret,days,account).await; }
    if fallback.is_empty() || fallback==primary { return fetch_image_history(primary,secret,days,account).await; }
    // Race the authenticated data request itself. A slow /health response must
    // not hide valid history, nor alter routing/cache used by active sessions.
    use futures_util::future::{select,Either};
    let a=fetch_image_history(primary,secret,days,account);let b=fetch_image_history(fallback,secret,days,account);
    futures_util::pin_mut!(a,b);
    match select(a,b).await {
        Either::Left((Ok(report),_))|Either::Right((Ok(report),_))=>Ok(report),
        Either::Left((Err(_),other))=>other.await,
        Either::Right((Err(_),other))=>other.await,
    }
}

pub async fn fetch_image_quota(base_url: &str, secret: &str) -> Result<Value, String> {
    let response = client()?.get(format!("{}/image-quotas", trim_url(base_url)))
        .header(AUTH_HEADER, secret).send_to(base_url).await.map_err(|e| e.to_string())?;
    response.error_for_status().map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())
}
const DEFAULT_TIMEOUT_SECS: u64 = 10;
const PROBE_TIMEOUT_SECS: u64 = 2;
// Without a separate connect limit, an address that silently drops packets only fails
// at the total timeout (10-100s). Looser than the probe (which has to finish a whole
// request in 2s), and short enough to fire inside the 5s/12s limits callers wrap around
// these requests.
const CONNECT_TIMEOUT_SECS: u64 = 3;
// 之前 60s：每分钟一次重探，破网情况下每分钟烧一次 2s LAN timeout（即便已经知道 LAN
// 不通）。300s 折衷：缓存命中率高得多，路径切换（家 LAN 回到办公室 WiFi）也只要等 5 min。
const CACHE_TTL_SECS: u64 = 300;

struct UrlCache {
    url: String,
    at: Instant,
}

fn url_cache() -> &'static Mutex<Option<UrlCache>> {
    static CACHE: OnceLock<Mutex<Option<UrlCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cached_url() -> Option<String> {
    let guard = url_cache().lock().ok()?;
    let c = guard.as_ref()?;
    if c.at.elapsed() < Duration::from_secs(CACHE_TTL_SECS) {
        Some(c.url.clone())
    } else {
        None
    }
}

fn set_cached_url(url: &str) {
    if let Ok(mut g) = url_cache().lock() {
        *g = Some(UrlCache {
            url: url.to_string(),
            at: Instant::now(),
        });
    }
}

pub fn invalidate_cached_url() {
    if let Ok(mut g) = url_cache().lock() {
        *g = None;
    }
}

/// Forget the cached address only while it is still the one that failed: another task
/// may already have picked a working one.
fn invalidate_cached_url_if(failed: &str) {
    if let Ok(mut g) = url_cache().lock() {
        if g.as_ref().is_some_and(|c| trim_url(&c.url) == trim_url(failed)) {
            eprintln!("[remote_client] {} 无响应，作废地址缓存，下次重新探测", failed);
            *g = None;
        }
    }
}

/// No response arrived: the connection failed, broke, or timed out. An HTTP error status
/// is a response. Timeouts count because a local SSH tunnel still accepts connections
/// while its far end is gone; if the Server was only slow, the cost is one extra probe.
fn is_connection_failure(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_request()
}

trait SendToServer {
    /// `send()` for requests to the address chosen by [`resolve_base_url`]. A connection
    /// failure drops that address from the cache, so the next caller probes again. The
    /// request itself is never repeated: a POST may have taken effect.
    async fn send_to(self, base_url: &str) -> reqwest::Result<reqwest::Response>;
}

impl SendToServer for reqwest::RequestBuilder {
    async fn send_to(self, base_url: &str) -> reqwest::Result<reqwest::Response> {
        let result = self.send().await;
        if result.as_ref().is_err_and(is_connection_failure) {
            invalidate_cached_url_if(base_url);
        }
        result
    }
}

async fn probe(url: &str) -> bool {
    // `.no_proxy()` 极重要：Server 永远是 LAN/ZeroTier 私有 IP，必须绕开系统代理。
    // 默认 reqwest 会读 macOS 系统代理（如用户开了 Clash 监听 127.0.0.1:7890）
    // 把所有 HTTP 请求都路由过去，Clash 处理不了 192.168/172.16 私有 IP → timeout。
    let Ok(c) = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(PROBE_TIMEOUT_SECS))
        .build()
    else {
        eprintln!("[remote_client] probe: client builder 失败 url={}", url);
        return false;
    };
    let probe_url = format!("{}/health", trim_url(url));
    let t0 = std::time::Instant::now();
    match c.get(&probe_url).send().await {
        Ok(r) => {
            let ok = r.status().is_success();
            eprintln!(
                "[remote_client] probe {} → HTTP {} ok={} t={:?}",
                probe_url,
                r.status().as_u16(),
                ok,
                t0.elapsed()
            );
            ok
        }
        Err(e) => {
            // 把 reqwest 的完整错误链打出来，能区分 timeout / connect refused /
            // permission denied (macOS Sequoia Local Network) / DNS 等。
            let mut chain = format!("{}", e);
            let mut source = std::error::Error::source(&e);
            while let Some(s) = source {
                chain.push_str(" | caused by: ");
                chain.push_str(&format!("{}", s));
                source = s.source();
            }
            eprintln!(
                "[remote_client] probe {} → ERR ({}) t={:?}",
                probe_url,
                chain,
                t0.elapsed()
            );
            false
        }
    }
}

/// 从 primary 和 fallback 中挑一个可用地址，带 300s 缓存。
///
/// 之前是「先串行探 primary（2s timeout）再 fallback」—— 用户网络切到不同子网时
/// LAN 不通，每次缓存过期都白白卡 2s 才用上 ZT。改成 **并行探测**：两条都起，谁先
/// 返 OK 用谁。最坏情况两条都坏，并行等到双方 timeout（仍是 2s 上限，比之前 4s 好）。
pub async fn resolve_base_url(primary: &str, fallback: &str) -> Result<String, String> {
    let p = primary.trim().to_string();
    let f = fallback.trim().to_string();
    if p.is_empty() && f.is_empty() {
        return Err("未配置 Server 地址".to_string());
    }
    // 缓存命中：必须匹配当前配置（防止 settings 改完仍用旧 URL）
    if let Some(c) = cached_url() {
        if c == p || c == f {
            return Ok(c);
        }
    }
    // 只配了一个的简单分支
    if p.is_empty() {
        if probe(&f).await {
            set_cached_url(&f);
            return Ok(f);
        }
        return Err(format!("Server 不可达（fallback={}）", f));
    }
    if f.is_empty() {
        if probe(&p).await {
            set_cached_url(&p);
            return Ok(p);
        }
        return Err(format!("Server 不可达（primary={}）", p));
    }

    // 双地址：并行探测，第一个返 OK 的赢。
    // futures_util::select 要求 future 实现 Unpin，pin_mut 给堆栈固定。
    use futures_util::{
        future::{select, Either},
        pin_mut,
    };
    let p_fut = async {
        let ok = probe(&p).await;
        (p.clone(), ok)
    };
    let f_fut = async {
        let ok = probe(&f).await;
        (f.clone(), ok)
    };
    pin_mut!(p_fut);
    pin_mut!(f_fut);

    let winner = match select(p_fut, f_fut).await {
        Either::Left(((url, true), _)) => Some(url),
        Either::Right(((url, true), _)) => Some(url),
        // 先回来的那条失败了 —— 等另一条
        Either::Left(((_, false), other)) => {
            let (url, ok) = other.await;
            if ok {
                Some(url)
            } else {
                None
            }
        }
        Either::Right(((_, false), other)) => {
            let (url, ok) = other.await;
            if ok {
                Some(url)
            } else {
                None
            }
        }
    };

    if let Some(url) = winner {
        set_cached_url(&url);
        Ok(url)
    } else {
        Err(format!("Server 不可达（primary={}, fallback={}）", p, f))
    }
}

/// Forward inference through the primary (LAN) whenever it is healthy.
/// Do not reuse the token API's fastest-address cache: a cached ZeroTier result
/// must not prevent recovery to LAN. Probes are bounded to two seconds and do
/// not replay the inference POST, whose outcome may be unknown after a failure.
pub async fn resolve_forward_base_url(primary: &str, fallback: &str) -> Result<String, String> {
    let p = trim_url(primary.trim());
    let f = trim_url(fallback.trim());
    if !p.is_empty() && probe(&p).await {
        return Ok(p);
    }
    if !f.is_empty() && f != p && probe(&f).await {
        return Ok(f);
    }
    Err(format!("Server 不可达（primary={}, fallback={}）", p, f))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteHealth {
    pub mode: String,
    pub version: String,
    pub account_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteToken {
    pub auth_json: Value,
    pub refresh_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAntigravityToken {
    pub account_id: String,
    pub access_token: String,
    pub project_id: String,
    pub expires_at: Option<String>,
}

/// 从 Mini Server 获取 Google 短期 access token 租约。
/// Server 按需刷新 RT；Client 只在内存中缓存 ST，不写 accounts.json。
pub async fn fetch_antigravity_token(
    base_url: &str,
    secret: &str,
    id: &str,
    force_refresh: bool,
) -> Result<RemoteAntigravityToken, String> {
    let url = format!("{}/accounts/{}/antigravity-token", trim_url(base_url), id);
    let client = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| error.to_string())?;
    let request = if force_refresh {
        client.post(url)
    } else {
        client.get(url)
    };
    let response = request
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|error| format!("Server Google token 租约失败: {error}"))?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        // Rolling upgrade: the old Mini build only has the generic token endpoint.
        // Read it once, project the response down to an ST-only in-memory lease, and
        // discard the returned auth document immediately. Never persist its RT locally.
        if !force_refresh
            && matches!(
                status,
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::METHOD_NOT_ALLOWED
            )
        {
            let legacy = fetch_token(base_url, secret, id).await?;
            let tokens = legacy
                .auth_json
                .get("tokens")
                .ok_or_else(|| "Legacy Server Google token response has no tokens".to_string())?;
            return Ok(RemoteAntigravityToken {
                account_id: id.to_string(),
                access_token: tokens
                    .get("access_token")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Legacy Server Google token response has no ST".to_string())?
                    .to_string(),
                project_id: legacy
                    .auth_json
                    .get("project_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        "Legacy Server Google token response has no project_id".to_string()
                    })?
                    .to_string(),
                expires_at: tokens
                    .get("expires_at")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            });
        }
        return Err(body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Server Google token 租约失败")
            .to_string());
    }
    serde_json::from_value(body).map_err(|error| error.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteQuotaEntry {
    pub id: String,
    #[serde(default)]
    pub rotation: Option<RotationPrefs>,
    #[serde(default)]
    pub cached_quota: Option<crate::account::CachedQuota>,
    #[serde(default)]
    pub workspace_name: Option<String>,
    #[serde(default)]
    pub workspace_role: Option<String>,
    #[serde(default)]
    pub empty_response_streak: u32,
    #[serde(default)]
    pub last_empty_response_at: Option<i64>,
    #[serde(default)]
    pub routing_override: Option<String>,
    #[serde(default)]
    pub proxy_node: Option<String>,
    #[serde(default)]
    pub proxy_error_streak: u32,
    #[serde(default)]
    pub last_proxy_error_at: Option<i64>,
    #[serde(default)]
    pub last_proxy_error: Option<String>,
    #[serde(default)]
    pub image_priority: i32,
    #[serde(default)]
    pub image_max_concurrency: Option<u32>,
    #[serde(default)]
    pub min_weekly_left_pct: Option<u32>,
    #[serde(default)]
    pub antigravity_model_quotas: Option<Value>,
    #[serde(default)]
    pub window_priming: Option<crate::account::WindowPrimingState>,
    #[serde(default)]
    pub is_banned: bool,
    #[serde(default)]
    pub is_token_invalid: bool,
    #[serde(default)]
    pub is_logged_out: bool,
    #[serde(default)]
    pub model_integrity: Option<crate::model_integrity::ModelIntegrity>,
}

fn client() -> Result<Client, String> {
    // 同 probe()：绕开系统代理，避免 Clash 截走 LAN/ZeroTier 流量。
    Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("构建 HTTP client 失败: {}", e))
}

fn trim_url(base: &str) -> String {
    base.trim_end_matches('/').to_string()
}

/// 健康检查（无需密钥也可拿到 Server 版本等信息）
pub async fn health(base_url: &str) -> Result<RemoteHealth, String> {
    let url = format!("{}/health", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .send_to(base_url)
        .await
        .map_err(|e| format!("连接 Server 失败: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Server /health 返回 {}", resp.status()));
    }
    resp.json::<RemoteHealth>()
        .await
        .map_err(|e| format!("解析 /health 响应失败: {}", e))
}

/// 测试连接+密钥是否正确（会拉 /accounts 看是否 200）
pub async fn test_auth(base_url: &str, secret: &str) -> Result<RemoteHealth, String> {
    let h = health(base_url).await?;
    let url = format!("{}/accounts", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("连接失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server /accounts 返回 {}", resp.status()));
    }
    Ok(h)
}

/// 列出 Server 上的所有账号
pub async fn list_accounts(base_url: &str, secret: &str) -> Result<Vec<Account>, String> {
    let url = format!("{}/accounts", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("请求失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let arr = body
        .get("accounts")
        .ok_or("响应缺少 accounts 字段")?
        .clone();
    serde_json::from_value(arr).map_err(|e| format!("反序列化账号列表失败: {}", e))
}

/// Google-only, token-free mirrors. This must not use the generic credential list.
pub async fn list_antigravity_accounts(
    base_url: &str,
    secret: &str,
) -> Result<Vec<Account>, String> {
    let response = client()?
        .get(format!("{}/antigravity/accounts", trim_url(base_url)))
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "Google account sync returned HTTP {}",
            response.status()
        ));
    }
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    let accounts: Vec<Account> =
        serde_json::from_value(body.get("accounts").cloned().unwrap_or(Value::Null))
            .map_err(|e| e.to_string())?;
    Ok(tokenless_google_accounts(accounts))
}

fn tokenless_google_accounts(mut accounts: Vec<Account>) -> Vec<Account> {
    accounts.retain(|account| account.is_antigravity_oauth());
    // Defense in depth: rebuild the allowed metadata even if Server regresses.
    for account in &mut accounts {
        account.refresh_token = None;
        account.auth_json = serde_json::json!({
            "provider":"antigravity", "email":account.name,
            "project_id":account.auth_json.get("project_id"),
            "model_quotas":account.auth_json.get("model_quotas"),
            "subscription_tier":account.auth_json.get("subscription_tier"),
            "subscription_tier_checked_at":account.auth_json.get("subscription_tier_checked_at"),
        });
    }
    accounts
}

#[cfg(test)]
mod google_mirror_tests {
    use super::*;

    async fn mock_forward_health(status: u16) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                socket.read(&mut request).await.unwrap();
                let response = format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn forward_address_prefers_primary_and_recovers_from_fallback() {
        let _cache = address_cache_tests::CACHE.lock().await;
        let (primary, primary_task) = mock_forward_health(200).await;
        let (fallback, fallback_task) = mock_forward_health(200).await;
        let (unhealthy, unhealthy_task) = mock_forward_health(503).await;
        // This path must not inherit a cached fallback from token API routing.
        set_cached_url(&fallback);
        assert_eq!(resolve_forward_base_url(&primary, &fallback).await.unwrap(), primary);
        assert_eq!(resolve_forward_base_url(&unhealthy, &fallback).await.unwrap(), fallback);
        assert_eq!(resolve_forward_base_url(&primary, &fallback).await.unwrap(), primary);
        assert_eq!(resolve_forward_base_url("", &fallback).await.unwrap(), fallback);
        assert!(resolve_forward_base_url(&unhealthy, "").await.is_err());
        primary_task.abort();
        fallback_task.abort();
        unhealthy_task.abort();
        invalidate_cached_url();
    }

    #[test]
    fn incoming_mirrors_cannot_carry_tokens_or_codex_accounts() {
        let mut store = crate::account::AccountStore::default();
        let google = store.add_antigravity_account("example@gmail.com".into(), serde_json::json!({
            "project_id":"p", "model_quotas":{"gemini-test":{"remaining_fraction":0.9}},
            "subscription_tier":"pro", "subscription_tier_checked_at":"now",
            "access_token":"top-secret-st", "tokens":{"access_token":"secret-st", "refresh_token":"secret-rt"},
        }), None);
        let mut codex = google.clone();
        codex.kind = crate::account::AccountKind::ChatgptOauth;
        let mirrors = tokenless_google_accounts(vec![google, codex]);
        assert_eq!(mirrors.len(), 1);
        assert!(mirrors[0].refresh_token.is_none());
        assert_eq!(mirrors[0].auth_json["project_id"], "p");
        assert_eq!(mirrors[0].auth_json["subscription_tier"], "pro");
        assert_eq!(mirrors[0].auth_json["subscription_tier_checked_at"], "now");
        assert_eq!(
            mirrors[0].auth_json["model_quotas"]["gemini-test"]["remaining_fraction"],
            0.9
        );
        let encoded = serde_json::to_string(&mirrors).unwrap();
        assert!(!encoded.contains("secret-st"));
        assert!(!encoded.contains("secret-rt"));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertOutcome {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub upserted: String,
    #[serde(default)]
    pub quota_refreshed: bool,
    #[serde(default)]
    pub quota_error: Option<String>,
}

/// 上传（upsert）单个账号到 Server。Server 会在写入后尝试刷新一次额度。
pub async fn upsert_account(
    base_url: &str,
    secret: &str,
    account: &Account,
) -> Result<UpsertOutcome, String> {
    let url = format!("{}/accounts", trim_url(base_url));
    let payload = serde_json::json!({ "account": account });
    // 上传 + 服务端刷额度 可能 10+ 秒，临时给 45s 超时；
    // `.no_proxy()` 极重要：Server 是 LAN/ZeroTier 私有 IP，不绕过 macOS 系统代理（Clash）
    // 会被截走 → 502 Bad Gateway。同 client() 设置。
    let c = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {}", e))?;
    let resp = c
        .post(&url)
        .header(AUTH_HEADER, secret)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&payload).map_err(|e| e.to_string())?)
        .send_to(base_url)
        .await
        .map_err(|e| format!("POST 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Server 返回 {}: {}", status, body));
    }
    resp.json::<UpsertOutcome>()
        .await
        .map_err(|e| format!("解析 upsert 响应失败: {}", e))
}

/// Client 模式把 Google OAuth code 交给权威 Server 完成交换。
/// 返回值是去除 token 的账号镜像，真实 refresh token 只落 Server。
pub async fn complete_antigravity_oauth(
    base_url: &str,
    secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<Account, String> {
    let url = format!("{}/antigravity/oauth/complete", trim_url(base_url));
    let response = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?
        .post(url)
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({"code": code, "redirect_uri": redirect_uri}))
        .send_to(base_url)
        .await
        .map_err(|e| format!("Server Google OAuth 请求失败: {e}"))?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Server Google OAuth 失败")
            .to_string());
    }
    serde_json::from_value(
        body.get("account")
            .cloned()
            .ok_or_else(|| "Server OAuth 响应缺少 account".to_string())?,
    )
    .map_err(|e| format!("解析 Google 账号镜像失败: {e}"))
}

/// 删除 Server 上指定账号
pub async fn delete_account(base_url: &str, secret: &str, id: &str) -> Result<(), String> {
    let url = format!("{}/accounts/{}", trim_url(base_url), id);
    let resp = client()?
        .delete(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("DELETE 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() && resp.status() != reqwest::StatusCode::NOT_FOUND {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    Ok(())
}

/// 拉取 Server 上所有账号的配额数据（client 模式下替代本地 quota_refresh）
pub async fn refresh_antigravity_quota(
    base_url: &str,
    secret: &str,
    id: &str,
) -> Result<std::collections::HashMap<String, crate::antigravity::quota::ModelQuota>, String> {
    let response = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(100))
        .build()
        .map_err(|error| error.to_string())?
        .post(format!(
            "{}/accounts/{}/antigravity-quota",
            trim_url(base_url),
            id
        ))
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|error| format!("Google 额度查询失败: {error}"))?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Server Google 额度查询失败")
            .to_string());
    }
    serde_json::from_value(
        body.get("model_quotas")
            .cloned()
            .ok_or("响应缺少模型额度")?,
    )
    .map_err(|error| error.to_string())
}

pub async fn fetch_all_quota(
    base_url: &str,
    secret: &str,
) -> Result<Vec<RemoteQuotaEntry>, String> {
    let url = format!("{}/quotas", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("GET /quotas 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let arr = body.get("quotas").ok_or("响应缺少 quotas 字段")?.clone();
    serde_json::from_value(arr).map_err(|e| format!("反序列化 quotas 失败: {}", e))
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteCurrent {
    pub current: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cached_quota: Option<crate::account::CachedQuota>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoteSwitchOutcome {
    #[serde(default)]
    pub switched: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub exhausted: bool,
    #[serde(default)]
    pub current: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub earliest_reset_at: Option<i64>,
}

pub async fn get_priority(base_url: &str, secret: &str) -> Result<crate::priority_sync::PriorityState, String> {
    client()?.get(format!("{}/routing/priority", trim_url(base_url)))
        .header(AUTH_HEADER, secret).send_to(base_url).await.map_err(|e| e.to_string())?
        .error_for_status().map_err(|e| e.to_string())?
        .json().await.map_err(|_| "Server does not support shared priority; update Server first".into())
}

pub async fn set_priority(base_url: &str, secret: &str, request: &crate::priority_sync::PriorityRequest) -> Result<crate::priority_sync::PriorityState, String> {
    let response = client()?.post(format!("{}/routing/priority", trim_url(base_url)))
        .header(AUTH_HEADER, secret).json(request).send_to(base_url).await.map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::CONFLICT {
        return Err("Priority changed on another machine; refresh accounts and retry".into());
    }
    response.error_for_status().map_err(|e| e.to_string())?
        .json().await.map_err(|_| "Server does not support shared priority; update Server first".into())
}

pub async fn fetch_identity(base_url: &str, secret: &str) -> Result<crate::client_identity::Identity, String> {
    let url = format!("{}/identity", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("GET /identity 失败: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    resp.json::<crate::client_identity::Identity>()
        .await
        .map_err(|e| format!("解析 /identity 响应失败: {}", e))
}

pub async fn get_current(base_url: &str, secret: &str) -> Result<RemoteCurrent, String> {
    let url = format!("{}/current", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("GET /current 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    resp.json::<RemoteCurrent>()
        .await
        .map_err(|e| format!("解析 /current 响应失败: {}", e))
}

pub async fn request_switch(
    base_url: &str,
    secret: &str,
    from: Option<&str>,
    reason: &str,
) -> Result<RemoteSwitchOutcome, String> {
    let url = format!("{}/switch", trim_url(base_url));
    let body = serde_json::json!({ "from": from, "reason": reason });
    let resp = client()?
        .post(&url)
        .header(AUTH_HEADER, secret)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body).map_err(|e| e.to_string())?)
        .send_to(base_url)
        .await
        .map_err(|e| format!("POST /switch 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    resp.json::<RemoteSwitchOutcome>()
        .await
        .map_err(|e| format!("解析 /switch 响应失败: {}", e))
}

/// 列出 Server 已安装的 skill 目录名
pub async fn list_remote_skills(base_url: &str, secret: &str) -> Result<Vec<String>, String> {
    let url = format!("{}/skills", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("GET /skills 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let arr = body.get("skills").ok_or("响应缺少 skills 字段")?.clone();
    serde_json::from_value(arr).map_err(|e| format!("反序列化 skills 失败: {}", e))
}

/// 将一个 skill zip 推送到 Server
pub async fn download_skills(base_url: &str, secret: &str) -> Result<crate::skills_pull::Bundle, String> {
    let mut response = Client::builder().no_proxy().connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS)).timeout(Duration::from_secs(90)).build().map_err(|e| e.to_string())?
        .get(format!("{}/skills/bundle", trim_url(base_url))).header(AUTH_HEADER, secret)
        .send_to(base_url).await.map_err(|e| e.to_string())?;
    if !response.status().is_success() { return Err(format!("Server Skills export returned {} (upgrade Server if unsupported)", response.status())); }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if bytes.len() + chunk.len() > 48 * 1024 * 1024 { return Err("Skills export too large".into()); }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

/// 将一个 skill zip 推送到 Server
pub async fn upload_skill(
    base_url: &str,
    secret: &str,
    name: &str,
    zip_bytes: Vec<u8>,
) -> Result<(), String> {
    let url = format!(
        "{}/skills/upload?name={}",
        trim_url(base_url),
        url_encode(name)
    );
    let resp = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("构建 HTTP client 失败: {}", e))?
        .post(&url)
        .header(AUTH_HEADER, secret)
        .header("Content-Type", "application/zip")
        .body(zip_bytes)
        .send_to(base_url)
        .await
        .map_err(|e| format!("POST /skills/upload 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Server 返回 {}: {}", status, body));
    }
    Ok(())
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// 请 Server 对某账号执行一次额度刷新，返回最新 UsageDisplay。
/// client 模式下本机不持 token，刷新必须由 Server 完成。
pub async fn refresh_account_quota(
    base_url: &str,
    secret: &str,
    id: &str,
) -> Result<crate::usage::UsageDisplay, String> {
    let url = format!("{}/accounts/{}/refresh", trim_url(base_url), id);
    // oauth refresh + /usage 可能 15s+，给 45s 超时
    // `.no_proxy()` 同 upsert_account：Server 是 LAN/ZeroTier 私有 IP
    let c = Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {}", e))?;
    let resp = c
        .post(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("POST /accounts/{}/refresh 失败: {}", id, e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    let status = resp.status();
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("解析刷新响应失败: {}", e))?;
    if !status.is_success() {
        let err = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("未知错误")
            .to_string();
        return Err(err);
    }
    let usage = body.get("usage").cloned().ok_or("响应缺少 usage 字段")?;
    let parsed: crate::usage::UsageDisplay =
        serde_json::from_value(usage).map_err(|e| format!("反序列化 usage 失败: {}", e))?;
    // 防御：旧版 Server 会把上游 503/空体「解析」成 plan_type=unknown + 100%/「未知」。
    // 那是假额度，绝不能写进本机 cached_quota 覆盖真实数据。Server 升级后此分支不应再触发。
    let plan = parsed.plan_type.to_lowercase();
    let looks_empty = (plan == "unknown" || plan.is_empty())
        && parsed.five_hour_reset == "未知"
        && parsed.weekly_reset == "未知"
        && parsed.five_hour_reset_at.is_none()
        && parsed.weekly_reset_at.is_none();
    if looks_empty {
        return Err(
            "USAGE_EMPTY_FROM_SERVER: Server 返回了空额度(unknown/未知)，可能是上游 503 被旧版误解析；已拒绝写缓存，请升级 Mini Mac 端或稍后重试"
                .to_string(),
        );
    }
    Ok(parsed)
}

/// solo 模式心跳：通知 Server "本机在接管全部保活"。
/// Server 收到后 TTL 内会跳过自己的 quota_refresh 循环，避免双端同时 refresh 撞 rotate。
pub async fn send_solo_heartbeat(
    base_url: &str,
    secret: &str,
    ttl_secs: i64,
) -> Result<(), String> {
    let url = format!("{}/solo/heartbeat", trim_url(base_url));
    let body = serde_json::json!({ "ttl_secs": ttl_secs });
    let resp = client()?
        .post(&url)
        .header(AUTH_HEADER, secret)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body).map_err(|e| e.to_string())?)
        .send_to(base_url)
        .await
        .map_err(|e| format!("心跳失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    Ok(())
}

/// 客户端切号同步：告诉 Server 本机刚切到了 new_id。
///
/// `apply_to_disk` 区分两种语义：
/// - `true`（client 模式）：Server 也跟着切——写 ~/.codex/auth.json，让 Server 那台机器的
///   codex 也用同一个号工作。两台机器永远在同一账号上，cache 一致、协作顺畅。
/// - `false`（solo 模式）：Server 仅更新 current 指针归档，**不写盘**。Server 那边可能
///   独立跑别的任务，不能被本机劫持。
pub async fn push_solo_switch(
    base_url: &str,
    secret: &str,
    new_id: &str,
    apply_to_disk: bool,
) -> Result<(), String> {
    let url = format!("{}/solo/current", trim_url(base_url));
    let body = serde_json::json!({ "current": new_id, "apply_to_disk": apply_to_disk });
    let resp = client()?
        .post(&url)
        .header(AUTH_HEADER, secret)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body).map_err(|e| e.to_string())?)
        .send_to(base_url)
        .await
        .map_err(|e| format!("push /solo/current 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    Ok(())
}

/// 拉取指定账号最新的 auth_json（Server 侧保活已保证新鲜）
/// Tell the Server which account is this Mac's phone anchor (or that it no longer
/// is), so the Server's routing keeps the anchor's text reserve as well.
pub async fn report_session_anchor(base_url: &str, secret: &str, id: &str, active: bool) -> Result<(), String> {
    client()?
        .post(format!("{}/session-anchor", trim_url(base_url)))
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({"id": id, "active": active}))
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn report_risk_state(
    base_url: &str,
    secret: &str,
    id: &str,
    empty_response_streak: u32,
    last_empty_response_at: Option<i64>,
    routing_override: Option<&str>,
) -> Result<(), String> {
    client()?
        .post(format!("{}/accounts/{}/risk-state", trim_url(base_url), id))
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({
            "empty_response_streak": empty_response_streak,
            "last_empty_response_at": last_empty_response_at,
            "routing_override": routing_override,
        }))
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn fetch_proxy_nodes(
    base_url: &str,
    secret: &str,
) -> Result<Vec<crate::proxy_nodes::ProxyNodeInfo>, String> {
    #[derive(Deserialize)]
    struct Resp {
        #[serde(default)]
        nodes: Vec<crate::proxy_nodes::ProxyNodeInfo>,
    }
    let resp = client()?
        .get(format!("{}/proxy-nodes", trim_url(base_url)))
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    let parsed: Resp = resp.json().await.map_err(|e| e.to_string())?;
    Ok(parsed.nodes)
}

pub async fn set_proxy_node(
    base_url: &str,
    secret: &str,
    id: &str,
    node: Option<&str>,
) -> Result<(), String> {
    client()?
        .post(format!("{}/accounts/{}/proxy-node", trim_url(base_url), id))
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({ "node": node }))
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn set_image_priority(
    base_url: &str,
    secret: &str,
    id: &str,
    priority: i32,
) -> Result<(), String> {
    client()?
        .post(format!("{}/accounts/{}/image-priority", trim_url(base_url), id))
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({ "priority": priority }))
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn set_image_max_concurrency(
    base_url: &str,
    secret: &str,
    id: &str,
    max_concurrency: Option<u32>,
) -> Result<(), String> {
    client()?
        .post(format!(
            "{}/accounts/{}/image-max-concurrency",
            trim_url(base_url),
            id
        ))
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({ "max_concurrency": max_concurrency }))
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn set_min_weekly_left(
    base_url: &str,
    secret: &str,
    id: &str,
    min_weekly_left_pct: Option<u32>,
) -> Result<(), String> {
    client()?
        .post(format!(
            "{}/accounts/{}/min-weekly-left",
            trim_url(base_url),
            id
        ))
        .header(AUTH_HEADER, secret)
        .json(&serde_json::json!({ "min_weekly_left_pct": min_weekly_left_pct }))
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn clear_image_limit(
    base_url: &str,
    secret: &str,
    id: &str,
) -> Result<(), String> {
    client()?
        .post(format!(
            "{}/accounts/{}/clear-image-limit",
            trim_url(base_url),
            id
        ))
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Server 的并发统计快照（`/concurrency`）。
pub async fn fetch_concurrency(base_url: &str, secret: &str) -> Result<serde_json::Value, String> {
    let url = format!("{}/concurrency", trim_url(base_url));
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("GET concurrency 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    resp.json::<serde_json::Value>()
        .await
        .map_err(|e| format!("解析并发统计失败: {}", e))
}

pub async fn fetch_token(base_url: &str, secret: &str, id: &str) -> Result<RemoteToken, String> {
    let url = format!("{}/accounts/{}/token", trim_url(base_url), id);
    let resp = client()?
        .get(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("GET token 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    resp.json::<RemoteToken>()
        .await
        .map_err(|e| format!("解析 token 响应失败: {}", e))
}

/// 让 Server 就地强制刷新指定账号的 access_token，返回刷新后的 auth_json。
/// 手机锚保活用:client 拉到的锚 token 快过期时打这个,Server 走单刷新者 locked_fresh
/// 路径刷新(不新增 reused 源),client 再把返回的新 token 写盘。
pub async fn refresh_token_now(
    base_url: &str,
    secret: &str,
    id: &str,
) -> Result<RemoteToken, String> {
    let url = format!("{}/accounts/{}/refresh-token", trim_url(base_url), id);
    let resp = client()?
        .post(&url)
        .header(AUTH_HEADER, secret)
        .send_to(base_url)
        .await
        .map_err(|e| format!("POST refresh-token 失败: {}", e))?;
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("共享密钥不正确".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("Server 返回 {}", resp.status()));
    }
    resp.json::<RemoteToken>()
        .await
        .map_err(|e| format!("解析 refresh-token 响应失败: {}", e))
}

#[cfg(test)]
mod image_history_transport_tests {
    use super::*;
    #[tokio::test]
    async fn history_uses_data_endpoint_without_short_health_probe() {
        use tokio::io::{AsyncReadExt,AsyncWriteExt};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address=listener.local_addr().unwrap();
        let server=tokio::spawn(async move {
            let (mut stream,_)=listener.accept().await.unwrap();let mut buf=[0u8;8192];let n=stream.read(&mut buf).await.unwrap();
            let request=String::from_utf8_lossy(&buf[..n]);
            assert!(request.starts_with("GET /image-history?days=7&account_id=test-account "));
            assert!(request.to_lowercase().contains("x-auth-token: test-secret"));
            tokio::time::sleep(Duration::from_millis(150)).await;
            let body=serde_json::json!({"timezone":"Asia/Taipei","from_day":"2026-11-29","rows":[],"recent":[],"sources":["local"],"warnings":[]}).to_string();
            let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let unavailable=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bad=unavailable.local_addr().unwrap();drop(unavailable);
        let report=fetch_image_history_best(&format!("http://{bad}"),&format!("http://{address}"),"test-secret",7,Some("test-account")).await.unwrap();
        assert_eq!(report.timezone,"Asia/Taipei");server.await.unwrap();
    }
}

#[cfg(test)]
mod address_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// The address cache is process-wide, so tests that use it take turns.
    pub(super) static CACHE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Clone, Copy)]
    enum Reply {
        Status(u16),
        HangUp,
    }

    /// Answers /health with 200 and everything else with `reply`; counts the latter.
    async fn server(reply: Reply) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut request = [0u8; 4096];
                    let n = socket.read(&mut request).await.unwrap_or(0);
                    let health = request[..n].starts_with(b"GET /health ");
                    if !health {
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                    let status = match reply {
                        _ if health => 200,
                        Reply::Status(status) => status,
                        Reply::HangUp => return,
                    };
                    let body = r#"{"auth_json":{},"refresh_token":null}"#;
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (url, hits)
    }

    async fn unreachable() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    #[tokio::test]
    async fn a_dead_address_is_replaced_on_the_very_next_request() {
        let _cache = CACHE.lock().await;
        let dead = unreachable().await;
        let (alive, hits) = server(Reply::Status(200)).await;
        set_cached_url(&dead);
        // The cached address is still trusted until a request actually fails on it.
        assert_eq!(resolve_base_url(&dead, &alive).await.unwrap(), dead);
        assert!(fetch_token(&dead, "test-secret", "test").await.is_err());
        assert_eq!(cached_url(), None);

        let base = resolve_base_url(&dead, &alive).await.unwrap();
        assert_eq!(base, alive);
        assert!(fetch_token(&base, "test-secret", "test").await.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(cached_url(), Some(alive));
        invalidate_cached_url();
    }

    #[tokio::test]
    async fn http_errors_keep_the_address() {
        let _cache = CACHE.lock().await;
        for status in [401, 404, 500, 503] {
            let (url, _) = server(Reply::Status(status)).await;
            set_cached_url(&url);
            assert!(fetch_token(&url, "test-secret", "test").await.is_err());
            assert_eq!(cached_url(), Some(url), "HTTP {status}");
        }
        invalidate_cached_url();
    }

    #[tokio::test]
    async fn an_address_that_accepts_but_never_answers_is_replaced() {
        let _cache = CACHE.lock().await;
        // Like a local SSH tunnel whose far end is gone: connecting works, nothing returns.
        let tunnel = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hung = format!("http://{}", tunnel.local_addr().unwrap());
        let (alive, _) = server(Reply::Status(200)).await;
        set_cached_url(&hung);
        let error = Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap()
            .get(&hung)
            .send_to(&hung)
            .await
            .unwrap_err();
        assert!(error.is_timeout() && !error.is_connect());
        assert_eq!(cached_url(), None);
        assert_eq!(resolve_base_url(&hung, &alive).await.unwrap(), alive);
        invalidate_cached_url();
    }

    #[tokio::test]
    async fn a_late_failure_does_not_drop_a_newer_address() {
        let _cache = CACHE.lock().await;
        let dead = unreachable().await;
        set_cached_url("http://127.0.0.1:9");
        assert!(fetch_token(&dead, "test-secret", "test").await.is_err());
        assert_eq!(cached_url().as_deref(), Some("http://127.0.0.1:9"));
        // A trailing slash in settings is still the same address.
        set_cached_url(&format!("{dead}/"));
        assert!(fetch_token(&dead, "test-secret", "test").await.is_err());
        assert_eq!(cached_url(), None);
    }

    #[tokio::test]
    async fn a_post_that_breaks_midway_is_sent_only_once() {
        let _cache = CACHE.lock().await;
        let (url, hits) = server(Reply::HangUp).await;
        set_cached_url(&url);
        assert!(request_switch(&url, "test-secret", None, "test").await.is_err());
        assert_eq!(cached_url(), None);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_address_that_drops_packets_fails_as_a_connection() {
        let _cache = CACHE.lock().await;
        // A full accept queue ignores new connections, like an unplugged host.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let address = listener.local_addr().unwrap();
        let mut held = Vec::new();
        while let Ok(Ok(stream)) = tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect(address),
        )
        .await
        {
            held.push(stream);
            assert!(held.len() < 64, "accept queue never filled");
        }
        let url = format!("http://{address}");
        set_cached_url(&url);
        let started = Instant::now();
        assert!(fetch_token(&url, "test-secret", "test").await.is_err());
        assert!(started.elapsed() < Duration::from_secs(CONNECT_TIMEOUT_SECS + 2));
        assert_eq!(cached_url(), None);
    }
}

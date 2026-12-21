use base64::{engine::general_purpose, Engine as _};
use rand::{rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

/// OpenAI 官方授权常量 (参考 codex-main)
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// 进程级共享 reqwest::Client：连接池可复用，避免每次 quota 刷新都跑 TLS 握手。
/// 给整个请求加了一个 connect+request 双限，避免少数账号让 /oauth/token 无限期挂起
/// （之前 heydsoneicke@gmail.com 的 "刷新不回来" 就是这个 case）。
///
/// OAuth 换码和 refresh 不在应用层指定代理，由系统网络层（Clash/TUN、250
/// 透明接管或环境变量代理）决定实际出口。
fn token_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(6))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .build()
            .expect("build shared oauth reqwest client")
    })
}

/// PKCE 相关的代码
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkceCodes {
    pub code_verifier: String,
    pub code_challenge: String,
}

/// 生成 PKCE 代码对 (与官方一致: 64字节)
pub fn generate_pkce() -> PkceCodes {
    let mut bytes = [0u8; 64];
    rng().fill_bytes(&mut bytes);

    // 生成 verifier (Base64URL 编码)
    let code_verifier = general_purpose::URL_SAFE_NO_PAD.encode(bytes);

    // 生成 challenge (SHA256 哈希后 Base64URL 编码)
    let mut hasher = Sha256::new();
    hasher.update(code_verifier.as_bytes());
    let code_challenge = general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize());

    PkceCodes {
        code_verifier,
        code_challenge,
    }
}

/// 令牌响应结构
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub expires_in: Option<u64>,
}

/// 用户信息预提取 (通过解析 id_token)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInfo {
    pub email: String,
    pub account_id: Option<String>,
}

/// 使用授权码交换访问令牌 (与官方一致: 手动拼接请求体)
pub async fn exchange_code(
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<TokenResponse, String> {
    exchange_code_with_proxy(code, redirect_uri, code_verifier, None).await
}

/// 使用授权码交换访问令牌；指定 `proxy_node` 时走该独立出口节点（fail-closed），避免首次换码裸连。
pub async fn exchange_code_with_proxy(
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    proxy_node: Option<&str>,
) -> Result<TokenResponse, String> {
    // 官方格式: 手动拼接字符串
    let body = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        urlencoding::encode(code),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(CLIENT_ID),
        urlencoding::encode(code_verifier)
    );

    let client = match proxy_node.map(str::trim).filter(|s| !s.is_empty()) {
        Some(node) => {
            let proxy_url = crate::proxy_nodes::proxy_url_for(node)
                .ok_or_else(|| format!("选定的出口节点 {node} 不在本地节点表（fail-closed）"))?;
            let proxy = reqwest::Proxy::all(&proxy_url)
                .map_err(|e| format!("构造节点代理 {node} ({proxy_url}) 失败: {e}"))?;
            reqwest::Client::builder()
                .proxy(proxy)
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(20))
                .build()
                .map_err(|e| format!("创建节点 HTTP 客户端失败: {e}"))?
        }
        None => token_client().clone(),
    };

    let response = client
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        // 真 codex 的 token 请求走 default_client，必带 originator + UA；对齐之。
        .header("User-Agent", crate::codex_ua::codex_user_agent())
        .header("originator", crate::codex_ua::CODEX_ORIGINATOR)
        .timeout(Duration::from_secs(20))
        .body(body)
        .send()
        .await
        .map_err(|e| format!("请求令牌失败: {}", e))?;

    if !response.status().is_success() {
        let error_body = response.text().await.unwrap_or_default();
        return Err(format!("OpenAI 返回错误: {}", error_body));
    }

    response
        .json::<TokenResponse>()
        .await
        .map_err(|e| format!("解析令牌响应失败: {}", e))
}

/// per-account rt 锁。OpenAI 的 rt 是单次使用 + 轮换：同账号并发 refresh 会让一方
/// 拿到 `refresh_token_reused`，rt 链断掉 → 死号。这把锁保证同账号同时只有一次
/// `refresh_access_token` 在飞，串行化所有调用点（Server 内的 quota_refresh /
/// keepalive / anchor / fetch_token / UI 触发）。**所有 rt 旋转都应该走 `_locked`
/// 版本**，裸 `refresh_access_token` 只留给 OAuth 初次换码（无 race，账号还没建）。
fn rt_lock_for(account_id: &str) -> Arc<AsyncMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut g = map.lock().expect("rt-locks map poisoned");
    g.entry(account_id.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

static ROTATED_REFRESH_TOKENS: OnceLock<StdMutex<HashMap<String, String>>> = OnceLock::new();

/// 最近一次成功轮换出的 refresh token。
///
/// 仅靠 mutex 仍会留下一个窗口：调用方可能在等待 mutex 前就从 store
/// 取出了旧 rt，拿到锁后再用这个旧 rt 请求 OpenAI。OpenAI 的 refresh token
/// 是一次性轮换的，这会直接产生 refresh_token_reused。这个进程内缓存让
/// 排队者在拿锁后改用前一个调用刚写出的新 rt；账号重启/重新登录后使用新的
/// account id，不会复用旧会话的缓存。
fn latest_rotated_refresh_token(account_id: &str) -> Option<String> {
    ROTATED_REFRESH_TOKENS
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|g| g.get(account_id).cloned())
}

fn remember_rotated_refresh_token(account_id: &str, refresh_token: Option<&String>) {
    let Some(refresh_token) = refresh_token else {
        return;
    };
    if let Ok(mut g) = ROTATED_REFRESH_TOKENS
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
    {
        g.insert(account_id.to_string(), refresh_token.clone());
    }
}

/// 锁保护版的 `refresh_access_token`：同 account_id 强串行。
/// 任何 Server 端调 OpenAI rotate rt 的地方都该用这个；裸版本只留给 OAuth 初次换码。
pub async fn refresh_access_token_locked(
    account_id: &str,
    refresh_token: &str,
) -> Result<TokenResponse, String> {
    let lock = rt_lock_for(account_id);
    let _guard = lock.lock().await;
    // 先尝试调用方传入的 token。若它是在排队等锁期间被前一个调用消费掉的，
    // OpenAI 会明确返回 refresh_token_reused；此时才使用本进程最近成功轮换出的
    // token 重试，避免把一次并发冲突扩大成账号失效，同时不影响重新登录后的新 rt。
    let client = crate::proxy_nodes::http_client_for_account_id(account_id)?;
    let ua = crate::codex_ua::codex_user_agent_for_account_id(account_id);
    let mut result = refresh_access_token_with_client(&client, &ua, refresh_token).await;
    if result
        .as_ref()
        .err()
        .map(|e| e.to_lowercase().contains("refresh_token_reused"))
        .unwrap_or(false)
    {
        if let Some(latest) =
            latest_rotated_refresh_token(account_id).filter(|latest| latest != refresh_token)
        {
            result = refresh_access_token_with_client(&client, &ua, &latest).await;
        }
    }
    if let Ok(ref tokens) = result {
        remember_rotated_refresh_token(account_id, tokens.refresh_token.as_ref());
    }
    result
}

/// store-aware 锁保护刷新：拿锁后**在锁内重新读取最新 rt**，而不是用调用方预先捕获的
/// rt。这样杜绝"调用方在排队等锁期间，rt 已被另一个刷新者(quota/keepalive/anchor/proxy)
/// 轮换掉，自己却仍用旧 rt → `refresh_token_reused`"的同机竞态。成功后在锁内把新 token
/// 写回 store，保证下一个等锁者读到最新 rt。Server 端周期性 rt 旋转(keepalive/anchor)都该用它。
pub async fn refresh_access_token_locked_fresh(
    store: &Arc<StdMutex<crate::account::AccountStore>>,
    account_id: &str,
) -> Result<TokenResponse, String> {
    let lock = rt_lock_for(account_id);
    let _guard = lock.lock().await;

    // 锁内读最新 rt（不持锁过 await：读完即释放 store 锁再发网络请求）
    let rt = {
        let s = store.lock().map_err(|_| "store 锁中毒".to_string())?;
        let acc = s
            .accounts
            .get(account_id)
            .ok_or_else(|| "账号不存在".to_string())?;
        if !acc.is_openai_account() {
            return Err("Non-OpenAI account cannot use OpenAI token refresh".to_string());
        }
        acc.refresh_token
            .clone()
            .or_else(|| crate::account::AccountStore::extract_refresh_token(&acc.auth_json))
            .ok_or_else(|| "缺 refresh_token".to_string())?
    };

    let client = crate::proxy_nodes::http_client_for_account_id(account_id)?;
    let ua = crate::codex_ua::codex_user_agent_for_account_id(account_id);
    let mut res = refresh_access_token_with_client(&client, &ua, &rt).await;
    if res
        .as_ref()
        .err()
        .map(|e| e.to_lowercase().contains("refresh_token_reused"))
        .unwrap_or(false)
    {
        if let Some(latest) =
            latest_rotated_refresh_token(account_id).filter(|latest| latest != &rt)
        {
            res = refresh_access_token_with_client(&client, &ua, &latest).await;
        }
    }

    // 成功则锁内写回，串行化的下一个调用就能读到最新 rt
    if let Ok(ref tokens) = res {
        remember_rotated_refresh_token(account_id, tokens.refresh_token.as_ref());
        if let Ok(mut s) = store.lock() {
            if let Some(acc) = s.accounts.get_mut(account_id) {
                crate::account::AccountStore::apply_refreshed_tokens(
                    acc,
                    tokens.access_token.clone(),
                    tokens.refresh_token.clone(),
                    tokens.id_token.clone(),
                    tokens.expires_in,
                );
                let _ = s.save();
            }
        }
    }

    res
}

/// 使用刷新令牌获取新访问令牌（默认客户端，供无账号上下文调用）
pub async fn refresh_access_token(refresh_token: &str) -> Result<TokenResponse, String> {
    refresh_access_token_with_client(
        token_client(),
        crate::codex_ua::codex_user_agent(),
        refresh_token,
    )
    .await
}

async fn refresh_access_token_with_client(
    client: &reqwest::Client,
    user_agent: &str,
    refresh_token: &str,
) -> Result<TokenResponse, String> {
    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", CLIENT_ID),
        ("refresh_token", refresh_token),
        ("scope", "openid profile email offline_access"),
    ];

    let mut last_err = String::new();
    let mut response = None;
    for attempt in 0..3 {
        match client
            .post(TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            // 真 codex 的 token 请求走 default_client，必带 originator + UA；对齐之。
            .header("User-Agent", user_agent)
            .header("originator", crate::codex_ua::CODEX_ORIGINATOR)
            .timeout(Duration::from_secs(15))
            .form(&params)
            .send()
            .await
        {
            Ok(r) => {
                response = Some(r);
                break;
            }
            Err(e) => {
                last_err = format!("刷新令牌失败: {}", e);
                if attempt < 2 {
                    // 200ms / 600ms 退避，避开瞬时抖动
                    tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 * 2 + 1))).await;
                }
            }
        }
    }
    let response = response.ok_or(last_err)?;

    if !response.status().is_success() {
        let error_body = response.text().await.unwrap_or_default();
        return Err(format!("刷新令牌被拒绝: {}", error_body));
    }

    response
        .json::<TokenResponse>()
        .await
        .map_err(|e| format!("解析刷新响应失败: {}", e))
}

/// 从 ID Token 中提取用户信息 (JWT 解析)
pub fn parse_user_info(id_token: &str) -> Option<UserInfo> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() < 2 {
        return None;
    }

    let payload = general_purpose::URL_SAFE_NO_PAD.decode(parts[1]).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&payload).ok()?;

    let email = json.get("email")?.as_str()?.to_string();

    // 从 OpenAI 特有的 claims 中获取 account_id
    let account_id = json
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    Some(UserInfo { email, account_id })
}

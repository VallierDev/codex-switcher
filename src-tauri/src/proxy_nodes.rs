//! Per-account (per-email) egress proxy node resolution & CPM alignment.
//!
//! Reads local per-node SOCKS5 inbounds from `~/.cpm/proxy/nodes.json` (list or map
//! format) and `~/.agy-cli-manager/proxy/nodes.json` (map format). Accounts bind by
//! node name only so Local Mac and Mini Mac can run different port numbers for the
//! same node.
//!
//! - Unbound accounts (`proxy_node = None`) keep using the system / Clash Verge
//!   default route (ChatGPT rule group).
//! - Bound accounts whose node is missing from the local table fail closed (never
//!   silently fall back to direct / default IP).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::SystemTime,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

type Table = BTreeMap<String, u16>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyNodeInfo {
    pub name: String,
    pub port: u16,
    /// `"annual250"` for 250 soft-router annual nodes, `"cpm"` for CPM / other nodes.
    pub group: String,
}

const ANNUAL_250_NODE_NAMES: &[&str] = &[
    "Self-199-CF",
    "Self-DE-CF",
    "Self-161-claude",
    "Self-LA-5804-HY2",
    "Self-LA-5804-Reality",
    "Self-167-claude",
    "Self-SG-5685-HY2",
    "Self-SG-5685-Reality",
    "Self-23-CF",
    "Self-VLESS-CDN-23",
    "Self-167-TUIC",
    "Self-FRA-Reality-Mux",
];

/// Oracle Osaka direct Reality node (`Self-199-osaka`) and legacy aliases excluded from selection.
const DISALLOWED_PROXY_NODE_NAMES: &[&str] = &[
    "Self-199-osaka",
    "161-claude",
    "161-TUIC",
    "161-CF",
];

pub fn is_disallowed_proxy_node(name: &str) -> bool {
    let trimmed = name.trim();
    DISALLOWED_PROXY_NODE_NAMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(trimmed))
}

/// 自建节点（`Self-` 前缀，如新加的 Self-TYO-Reality-Mux）一律归入顶部的自建组，
/// 不必每加一台就改名单；名单只兜底历史上不带前缀的命名。
pub fn is_annual_250_node(name: &str) -> bool {
    let trimmed = name.trim();
    !is_disallowed_proxy_node(trimmed)
        && (trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("self-"))
            || ANNUAL_250_NODE_NAMES
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(trimmed)))
}

fn candidate_nodes_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    vec![
        home.join(".cpm/proxy/nodes.json"),
        home.join(".agy-cli-manager/proxy/nodes.json"),
    ]
}

fn cpm_profiles_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join("Library/Application Support/Chrome Profile Manager/profiles.json"))
}

static CACHE: LazyLock<Mutex<Option<(Vec<Option<SystemTime>>, Table)>>> =
    LazyLock::new(|| Mutex::new(None));

fn table() -> Table {
    let paths = candidate_nodes_paths();
    let stamps: Vec<Option<SystemTime>> = paths
        .iter()
        .map(|p| fs::metadata(p).ok().and_then(|m| m.modified().ok()))
        .collect();
    let Ok(mut cache) = CACHE.lock() else {
        return Table::new();
    };
    if let Some((cached_stamps, cached_table)) = cache.as_ref() {
        if *cached_stamps == stamps {
            return cached_table.clone();
        }
    }
    let mut merged = Table::new();
    // Load in priority order: CPM nodes.json first (active verge-mihomo on Local Mac),
    // then agy-cli-manager nodes.json (active mihomo on Mini Mac) for any missing entries.
    for path in &paths {
        if let Some(entries) = load_nodes_file(path) {
            for (name, port) in entries {
                merged.entry(name).or_insert(port);
            }
        }
    }
    *cache = Some((stamps, merged.clone()));
    merged
}

pub fn load_nodes_file(path: &Path) -> Option<Table> {
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let nodes = value.get("nodes")?;
    let mut out = Table::new();
    if let Some(obj) = nodes.as_object() {
        for (name, port) in obj {
            if let Some(port) = port.as_u64().and_then(|p| u16::try_from(p).ok()) {
                if port > 0 {
                    out.insert(name.clone(), port);
                }
            }
        }
        return Some(out);
    }
    if let Some(arr) = nodes.as_array() {
        for item in arr {
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(port) = item
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
            else {
                continue;
            };
            if !name.trim().is_empty() && port > 0 {
                out.insert(name.trim().to_string(), port);
            }
        }
        return Some(out);
    }
    None
}

pub fn proxy_port_for(node: &str) -> Option<u16> {
    let trimmed = node.trim();
    if is_disallowed_proxy_node(trimmed) {
        return None;
    }
    table().get(trimmed).copied()
}

pub fn required_port_for(node: &str) -> Result<u16, String> {
    proxy_port_for(node).ok_or_else(|| {
        format!("账号绑定的出口节点 {node} 不在本地节点表 nodes.json 中（fail-closed，禁止回退默认 IP）")
    })
}

pub fn proxy_url_for(node: &str) -> Option<String> {
    proxy_port_for(node).map(|port| format!("socks5h://127.0.0.1:{port}"))
}

pub fn list_nodes() -> Vec<ProxyNodeInfo> {
    let mut annual = Vec::new();
    let mut other = Vec::new();
    for (name, port) in table() {
        if is_disallowed_proxy_node(&name) {
            continue;
        }
        let is_annual = is_annual_250_node(&name);
        let info = ProxyNodeInfo {
            name,
            port,
            group: if is_annual {
                "annual250".to_string()
            } else {
                "cpm".to_string()
            },
        };
        if is_annual {
            annual.push(info);
        } else {
            other.push(info);
        }
    }
    annual.extend(other);
    annual
}

/// Normalize an account's display name / email to a canonical lowercase email key
/// so multiple workspaces/seats under the same email share one egress node.
pub fn normalize_email_key(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.contains('@') {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Load `lowercased_email -> proxy_node` from Chrome Profile Manager's `profiles.json`.
pub fn load_cpm_email_proxy_map() -> HashMap<String, String> {
    let Some(path) = cpm_profiles_path() else {
        return HashMap::new();
    };
    load_cpm_email_proxy_map_from(&path)
}

pub fn load_cpm_email_proxy_map_from(path: &Path) -> HashMap<String, String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return HashMap::new();
    };
    let profiles = value
        .get("profiles")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());
    let Some(profiles) = profiles else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for profile in profiles {
        if profile
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(node) = profile
            .get("proxy_node")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !is_disallowed_proxy_node(s))
        else {
            continue;
        };
        for field in ["account_email", "name"] {
            if let Some(raw_email) = profile.get(field).and_then(Value::as_str) {
                if let Some(email) = normalize_email_key(raw_email) {
                    map.entry(email).or_insert_with(|| node.to_string());
                }
            }
        }
    }
    map
}

pub fn cpm_node_for_email(email: &str) -> Option<String> {
    let key = normalize_email_key(email)?;
    load_cpm_email_proxy_map().remove(&key)
}

/// Open a TCP tunnel to `target_host:target_port` through a local SOCKS5 inbound
/// (`127.0.0.1:proxy_port`) using RFC 1928 domain-name CONNECT (remote DNS).
pub async fn connect_via_socks5(
    proxy_port: u16,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    let host_bytes = target_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err(format!("invalid target host for socks5: {target_host}"));
    }
    let mut stream = TcpStream::connect(("127.0.0.1", proxy_port))
        .await
        .map_err(|e| format!("socks5 127.0.0.1:{proxy_port} connect failed: {e}"))?;
    let _ = stream.set_nodelay(true);

    // 1. Greeting: VER=5, NMETHODS=1, METHOD=0 (no auth)
    stream
        .write_all(&[0x05, 0x01, 0x00])
        .await
        .map_err(|e| format!("socks5 greeting write failed: {e}"))?;
    let mut greet_resp = [0u8; 2];
    stream
        .read_exact(&mut greet_resp)
        .await
        .map_err(|e| format!("socks5 greeting read failed: {e}"))?;
    if greet_resp[0] != 0x05 || greet_resp[1] != 0x00 {
        return Err(format!(
            "socks5 greeting rejected: ver={} method={}",
            greet_resp[0], greet_resp[1]
        ));
    }

    // 2. CONNECT request: VER=5, CMD=1 (CONNECT), RSV=0, ATYP=3 (DOMAIN)
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("socks5 connect write failed: {e}"))?;

    // 3. Reply header: VER, REP, RSV, ATYP
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("socks5 connect reply read failed: {e}"))?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(format!("socks5 connect failed: reply_code={}", head[1]));
    }
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("socks5 ipv4 tail read failed: {e}"))?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("socks5 domain len read failed: {e}"))?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("socks5 domain tail read failed: {e}"))?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            stream
                .read_exact(&mut skip)
                .await
                .map_err(|e| format!("socks5 ipv6 tail read failed: {e}"))?;
        }
        other => return Err(format!("socks5 unknown atyp: {other}")),
    }
    Ok(stream)
}

/// Expose a SOCKS5 node as a loopback HTTP CONNECT proxy and return its port.
///
/// The codex CLI only speaks HTTP proxies: given `socks5h://` it still sends a raw
/// `CONNECT` to the SOCKS port. The node is resolved per connection and a failure
/// is reported to the caller, never routed around.
pub async fn http_connect_bridge(node: &str) -> Result<u16, String> {
    static BRIDGES: LazyLock<tokio::sync::Mutex<HashMap<String, u16>>> =
        LazyLock::new(Default::default);
    let node = node.trim().to_string();
    required_port_for(&node)?;
    let mut bridges = BRIDGES.lock().await;
    if let Some(port) = bridges.get(&node) {
        return Ok(*port);
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| format!("启动节点桥接失败: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let bridge_node = node.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((client, _)) => {
                    let node = bridge_node.clone();
                    tokio::spawn(async move {
                        serve_connect(client, |_| Exit::node(&node)).await;
                    });
                }
                Err(e) => {
                    eprintln!("[NodeBridge] {bridge_node} accept 失败: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
    bridges.insert(node, port);
    Ok(port)
}

/// Loopback port of the exit proxy used by the everyday codex (`~/.codex`).
pub const CODEX_EXIT_PORT: u16 = 18082;

enum Exit {
    Socks(u16),
    Direct,
    Blocked(String),
}

impl Exit {
    fn node(node: &str) -> Self {
        required_port_for(node).map_or_else(Exit::Blocked, Exit::Socks)
    }
}

fn is_openai_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ["chatgpt.com", "openai.com", "openai.org", "oaiusercontent.com", "oaistatic.com"]
        .iter()
        .any(|d| host == *d || host.strip_suffix(d).is_some_and(|sub| sub.ends_with('.')))
}

/// OpenAI traffic of the everyday codex leaves through the node of whichever account is
/// logged in on disk, looked up per connection so it follows account switches.
fn codex_exit_for(host: &str, disk_token: Option<&str>) -> Exit {
    if !is_openai_host(host) {
        return Exit::Direct;
    }
    let node = disk_token.and_then(email_from_jwt).and_then(|email| {
        ACCOUNT_BINDINGS.lock().ok().and_then(|g| g.by_email.get(&email).cloned()).flatten()
    });
    node.map_or(Exit::Direct, |node| Exit::node(&node))
}

/// codex sends inference to Switcher via `openai_base_url`, but workspace checks, token
/// refresh and analytics go straight to OpenAI. `~/.codex/.env` points those here.
pub async fn serve_codex_exit_proxy() {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", CODEX_EXIT_PORT)).await {
        Ok(listener) => listener,
        Err(e) => return eprintln!("[CodexExit] 绑定端口 {CODEX_EXIT_PORT} 失败: {e}"),
    };
    println!("[CodexExit] 出口代理已启动 127.0.0.1:{CODEX_EXIT_PORT}");
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                tokio::spawn(serve_connect(client, |host| {
                    let auth = crate::account::AccountStore::read_codex_auth().ok();
                    let token = auth
                        .as_ref()
                        .and_then(crate::account::AccountStore::extract_access_token);
                    codex_exit_for(host, token.as_deref())
                }));
            }
            Err(e) => {
                eprintln!("[CodexExit] accept 失败: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

async fn serve_connect(mut client: TcpStream, exit_for: impl Fn(&str) -> Exit) {
    const MAX_HEAD: usize = 16 * 1024;
    let mut head = Vec::new();
    // Byte-wise so nothing after the blank line is consumed before the tunnel starts.
    while !head.ends_with(b"\r\n\r\n") {
        match client.read_u8().await {
            Ok(byte) if head.len() < MAX_HEAD => head.push(byte),
            _ => return,
        }
    }
    let Some((host, port)) = parse_connect_target(&head) else {
        let _ = client
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n")
            .await;
        return;
    };
    let upstream = match exit_for(&host) {
        Exit::Socks(socks) => connect_via_socks5(socks, &host, port).await,
        Exit::Direct => TcpStream::connect((host.as_str(), port)).await.map_err(|e| e.to_string()),
        Exit::Blocked(reason) => Err(reason),
    };
    match upstream {
        Ok(mut upstream) => {
            if client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_ok()
            {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
        }
        Err(e) => {
            eprintln!("[NodeBridge] {host}:{port} 连接失败: {e}");
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    }
}

fn parse_connect_target(head: &[u8]) -> Option<(String, u16)> {
    let line = std::str::from_utf8(head).ok()?.lines().next()?;
    let mut parts = line.split(' ');
    if parts.next()? != "CONNECT" {
        return None;
    }
    let (host, port) = parts.next()?.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (!host.is_empty()).then_some((host.to_string(), port.parse().ok()?))
}

/// Exit IP as seen by chatgpt.com through an HTTP proxy on loopback.
pub async fn exit_ip_via_http_proxy(proxy_port: u16) -> Result<String, String> {
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{proxy_port}"))
        .map_err(|e| e.to_string())?;
    let trace = reqwest::Client::builder()
        .proxy(proxy)
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .map_err(|e| e.to_string())?
        .get("https://chatgpt.com/cdn-cgi/trace")
        .send()
        .await
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    let field = |key: &str| trace.lines().find_map(|l| l.strip_prefix(key));
    let ip = field("ip=").ok_or("出口探测响应里没有 IP")?;
    Ok(format!("{ip} {}", field("loc=").unwrap_or("")).trim().to_string())
}

/// The node bound to an account, or an error: for callers that must not use the default exit.
pub fn required_node_for_account(account_id: &str) -> Result<String, String> {
    ACCOUNT_BINDINGS
        .lock()
        .ok()
        .and_then(|g| g.by_id.get(account_id).and_then(|(_, node)| node.clone()))
        .ok_or_else(|| "该账号未绑定出口节点，已拒绝启动（避免从默认 IP 出口）".to_string())
}

#[derive(Default)]
struct AccountBindingRegistry {
    by_id: HashMap<String, (String, Option<String>)>,
    by_email: HashMap<String, Option<String>>,
}

static ACCOUNT_BINDINGS: LazyLock<Mutex<AccountBindingRegistry>> =
    LazyLock::new(|| Mutex::new(AccountBindingRegistry::default()));

static ISOLATED_HTTP_CLIENTS: LazyLock<Mutex<HashMap<(String, String), reqwest::Client>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Keep the process-global account -> (email, proxy_node) table synced so background
/// `usage.rs` and `oauth.rs` requests automatically exit via each account's own node
/// and isolated per-email TCP/TLS connection pool.
pub fn sync_account_bindings(accounts: &HashMap<String, crate::account::Account>) {
    let mut by_id = HashMap::new();
    let mut by_email: HashMap<String, Option<String>> = HashMap::new();
    for (id, acc) in accounts {
        if !acc.is_chatgpt_oauth() {
            continue;
        }
        let email_key = normalize_email_key(&acc.name).unwrap_or_else(|| id.clone());
        let node = acc
            .proxy_node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        by_id.insert(id.clone(), (email_key.clone(), node.clone()));
        if node.is_some() || !by_email.contains_key(&email_key) {
            by_email.insert(email_key, node);
        }
    }
    if let Ok(mut guard) = ACCOUNT_BINDINGS.lock() {
        guard.by_id = by_id;
        guard.by_email = by_email;
    }
}

pub fn email_from_jwt(token: &str) -> Option<String> {
    use base64::Engine as _;
    let payload_b64 = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let raw = val
        .get("https://api.openai.com/profile")
        .and_then(|p| p.get("email"))
        .and_then(|v| v.as_str())
        .or_else(|| val.get("email").and_then(|v| v.as_str()))?;
    normalize_email_key(raw)
}

fn build_isolated_http_client(
    email_key: &str,
    proxy_node: Option<&str>,
) -> Result<reqwest::Client, String> {
    let route_key = match proxy_node.map(str::trim).filter(|s| !s.is_empty()) {
        Some(node_name) => {
            let Some(proxy_url) = proxy_url_for(node_name) else {
                return Err(format!(
                    "账号绑定的出口节点 {} 不在本地节点表 nodes.json 中（fail-closed，禁止回退默认 IP）",
                    node_name
                ));
            };
            proxy_url
        }
        None => "default".to_string(),
    };
    let cache_key = (email_key.to_string(), route_key.clone());
    if let Ok(cache) = ISOLATED_HTTP_CLIENTS.lock() {
        if let Some(client) = cache.get(&cache_key) {
            return Ok(client.clone());
        }
    }
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(6))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .pool_max_idle_per_host(4);
    if route_key != "default" {
        let proxy = reqwest::Proxy::all(&route_key)
            .map_err(|e| format!("proxy node ({route_key}) invalid: {e}"))?;
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .map_err(|e| format!("build isolated http client failed: {e}"))?;
    if let Ok(mut cache) = ISOLATED_HTTP_CLIENTS.lock() {
        cache.insert(cache_key, client.clone());
    }
    Ok(client)
}

/// Look up the normalized email key for a store account ID from the synced registry.
pub fn email_for_account_id(account_id: &str) -> Option<String> {
    ACCOUNT_BINDINGS
        .lock()
        .ok()
        .and_then(|g| g.by_id.get(account_id).map(|(email, _)| email.clone()))
}

/// Return a per-email isolated `reqwest::Client` routed through the account's bound
/// `proxy_node` (fail-closed if bound node is missing from `nodes.json`).
pub fn http_client_for_account_id(account_id: &str) -> Result<reqwest::Client, String> {
    let binding = ACCOUNT_BINDINGS
        .lock()
        .ok()
        .and_then(|g| g.by_id.get(account_id).cloned());
    let (email_key, node) = match binding {
        Some((email, node)) => (email, node),
        None => (account_id.to_string(), None),
    };
    build_isolated_http_client(&email_key, node.as_deref())
}

/// Return a per-email isolated `reqwest::Client` resolved from `fallback_account_id`
/// or the JWT `email` claim in `access_token`, routed through its bound `proxy_node`.
pub fn http_client_for_token(
    access_token: &str,
    fallback_account_id: Option<&str>,
) -> Result<reqwest::Client, String> {
    if let Some(aid) = fallback_account_id.filter(|s| !s.is_empty()) {
        if let Some((email, node)) = ACCOUNT_BINDINGS
            .lock()
            .ok()
            .and_then(|g| g.by_id.get(aid).cloned())
        {
            return build_isolated_http_client(&email, node.as_deref());
        }
    }
    if let Some(email) = email_from_jwt(access_token) {
        let node = ACCOUNT_BINDINGS
            .lock()
            .ok()
            .and_then(|g| g.by_email.get(&email).cloned())
            .flatten();
        return build_isolated_http_client(&email, node.as_deref());
    }
    build_isolated_http_client("__anon__", None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "codex-proxy-nodes-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn loads_both_list_and_map_nodes_json_formats() {
        let list_path = temp_file(
            r#"{"port_base":40000,"nodes":[{"name":"CR-台湾-B","port":40261},{"name":"Self-167-TUIC","port":40272}]}"#,
        );
        let map_path = temp_file(r#"{"port_base":40000,"nodes":{"美国-D":38027,"Self-199-osaka":40203}}"#);

        let list_table = load_nodes_file(&list_path).unwrap();
        assert_eq!(list_table.get("CR-台湾-B"), Some(&40261));
        assert_eq!(list_table.get("Self-167-TUIC"), Some(&40272));

        let map_table = load_nodes_file(&map_path).unwrap();
        assert_eq!(map_table.get("美国-D"), Some(&38027));
        assert_eq!(map_table.get("Self-199-osaka"), Some(&40203));

        assert!(is_annual_250_node("Self-167-TUIC"));
        assert!(is_annual_250_node("Self-199-CF"));
        assert!(is_annual_250_node("Self-161-claude"));
        assert!(is_annual_250_node("Self-TYO-Reality-Mux"));
        assert!(is_annual_250_node("Self-NL56-Reality-Mux"));
        assert!(!is_annual_250_node("Self-199-osaka"));
        assert!(is_disallowed_proxy_node("Self-199-osaka"));
        assert!(!is_disallowed_proxy_node("Self-161-claude"));
        assert!(!is_annual_250_node("CR-台湾-B"));

        let _ = fs::remove_file(list_path);
        let _ = fs::remove_file(map_path);
    }

    #[test]
    fn loads_cpm_email_to_proxy_node_mapping() {
        let cpm_path = temp_file(
            r#"{
                "profiles": [
                    {"name": "RobainaMcpheeters@gmail.com", "account_email": "robainamcpheeters@gmail.com", "proxy_node": "CR-台湾-B", "archived": false},
                    {"name": "archived@gmail.com", "proxy_node": "美国-D", "archived": true}
                ]
            }"#,
        );
        let map = load_cpm_email_proxy_map_from(&cpm_path);
        assert_eq!(
            map.get("robainamcpheeters@gmail.com").map(String::as_str),
            Some("CR-台湾-B")
        );
        assert!(!map.contains_key("archived@gmail.com"));
        let _ = fs::remove_file(cpm_path);
    }

    #[tokio::test]
    async fn connect_bridge_tunnels_through_socks_and_never_goes_direct() {
        // Minimal SOCKS5 node: records the requested host, then echoes the tunnel.
        let node = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks = node.local_addr().unwrap().port();
        let seen = tokio::spawn(async move {
            let (mut s, _) = node.accept().await.unwrap();
            let mut greet = [0u8; 3];
            s.read_exact(&mut greet).await.unwrap();
            s.write_all(&[5, 0]).await.unwrap();
            let mut head = [0u8; 5];
            s.read_exact(&mut head).await.unwrap();
            let mut rest = vec![0u8; head[4] as usize + 2];
            s.read_exact(&mut rest).await.unwrap();
            s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            let mut ping = [0u8; 4];
            s.read_exact(&mut ping).await.unwrap();
            s.write_all(&ping).await.unwrap();
            String::from_utf8(rest[..head[4] as usize].to_vec()).unwrap()
        });
        async fn dial(socks: Option<u16>, request: &[u8]) -> TcpStream {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            tokio::spawn(async move {
                let (c, _) = l.accept().await.unwrap();
                serve_connect(c, |_| socks.map_or(Exit::Blocked("no node".into()), Exit::Socks)).await;
            });
            let mut c = TcpStream::connect(addr).await.unwrap();
            c.write_all(request).await.unwrap();
            c
        }
        async fn status(c: &mut TcpStream) -> String {
            let mut buf = [0u8; 12];
            c.read_exact(&mut buf).await.unwrap();
            String::from_utf8(buf.to_vec()).unwrap()
        }

        let connect = b"CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\nping";
        let mut ok = dial(Some(socks), connect).await;
        assert_eq!(status(&mut ok).await, "HTTP/1.1 200");
        let mut tail = String::new();
        ok.read_to_string(&mut tail).await.unwrap();
        assert!(tail.ends_with("\r\n\r\nping"));
        assert_eq!(seen.await.unwrap(), "chatgpt.com");

        // Node missing or down: an error, not a direct connection.
        assert_eq!(status(&mut dial(None, connect).await).await, "HTTP/1.1 502");
        assert_eq!(status(&mut dial(Some(socks), connect).await).await, "HTTP/1.1 502");
        let plain = b"GET http://chatgpt.com/ HTTP/1.1\r\n\r\n";
        assert_eq!(status(&mut dial(Some(socks), plain).await).await, "HTTP/1.1 405");
    }

    #[test]
    fn everyday_codex_uses_the_logged_in_accounts_node_for_openai_only() {
        use base64::Engine as _;
        let jwt = |email: &str| {
            let payload = serde_json::json!({"https://api.openai.com/profile": {"email": email}});
            format!("e.{}.s", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string()))
        };
        {
            // Unique keys: the registry is process-global and shared with other tests.
            let mut g = ACCOUNT_BINDINGS.lock().unwrap();
            g.by_email.insert("exit-bound@x.com".into(), Some("no-such-node".into()));
            g.by_email.insert("exit-unbound@x.com".into(), None);
        }
        let bound = jwt("exit-bound@x.com");
        for host in ["chatgpt.com", "ab.chatgpt.com", "auth.openai.com", "CHATGPT.COM."] {
            assert!(matches!(codex_exit_for(host, Some(&bound)), Exit::Blocked(_)), "{host}");
        }
        for host in ["github.com", "notchatgpt.com", "chatgpt.com.evil.net"] {
            assert!(matches!(codex_exit_for(host, Some(&bound)), Exit::Direct), "{host}");
        }
        assert!(matches!(codex_exit_for("chatgpt.com", Some(&jwt("exit-unbound@x.com"))), Exit::Direct));
        assert!(matches!(codex_exit_for("chatgpt.com", None), Exit::Direct));
    }

    /// `NODE_BRIDGE_NODES=a,b cargo test live_bridge -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "live: needs running local nodes"]
    async fn live_bridge_exits_through_each_node() {
        for node in std::env::var("NODE_BRIDGE_NODES").unwrap().split(',') {
            let port = http_connect_bridge(node).await.unwrap();
            println!("{node} -> {:?}", exit_ip_via_http_proxy(port).await);
        }
    }

    #[test]
    fn jwt_email_extraction_and_fail_closed_binding() {
        use base64::Engine as _;
        let payload = serde_json::json!({
            "https://api.openai.com/profile": { "email": "User.Test@Example.COM" }
        })
        .to_string();
        let jwt = format!(
            "eyJ0eXAiOiJKV1QifQ.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
        );
        assert_eq!(email_from_jwt(&jwt).as_deref(), Some("user.test@example.com"));
        // Bound to a disallowed/nonexistent node must fail closed.
        let err = build_isolated_http_client("user.test@example.com", Some("Self-199-osaka")).unwrap_err();
        assert!(err.contains("fail-closed"));
    }
}

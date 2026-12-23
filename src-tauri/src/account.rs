//! Codex Switcher - 账号管理模块
//!
//! 处理多个 Codex 账号的存储、切换和管理
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 应用全局设置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// 应用运行时，自动兑现十分钟内到期的重置券。
    #[serde(default)]
    pub auto_redeem_expiring_credits: bool,
    /// 手工指定优先消耗套餐额度的订阅账号；耗尽/失效时回退默认选号。
    #[serde(default)]
    pub priority_account_id: Option<String>,
    #[serde(default)]
    pub priority_revision: u64,
    /// 是否在切换账号后自动重载 IDE
    #[serde(default)]
    pub auto_reload_ide: bool,

    /// 主力 IDE: "Windsurf" | "Antigravity" | "Cursor" | "VSCode"
    #[serde(default = "default_primary_ide")]
    pub primary_ide: String,

    /// 是否使用杀进程方式重启（Windsurf 推荐）
    #[serde(default)]
    pub use_pkill_restart: bool,

    /// 后台自动刷新 Token
    #[serde(default = "default_false")]
    pub background_refresh: bool,

    /// 刷新间隔（分钟）
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval_minutes: u32,

    /// 非活跃账号在距离失效前多少天开始保活刷新
    #[serde(default = "default_inactive_refresh_days")]
    pub inactive_refresh_days: u32,

    /// 界面配色方案
    #[serde(default = "default_theme_palette")]
    pub theme_palette: String,

    /// 是否允许智能切号自动切换到免费账号
    #[serde(default = "default_false")]
    pub allow_auto_switch_to_free: bool,

    /// 生图 `/images` 候选池全部 429 受限时，是否自动改走 `/responses` 内置 `image_generation` 工具兜底（消耗文本额度）
    #[serde(default = "default_false")]
    pub image_responses_fallback_enabled: bool,

    /// 是否启用本地代理服务器
    #[serde(default = "default_false")]
    pub proxy_enabled: bool,

    /// 代理服务器端口
    #[serde(default = "default_proxy_port")]
    pub proxy_port: u16,

    /// 允许局域网设备访问代理
    #[serde(default)]
    pub proxy_allow_lan: bool,

    /// 5h 配额预防性切号阈值（0=仅429触发，10=剩余<10%时切）
    #[serde(default)]
    pub proxy_threshold_5h: u8,

    /// 周配额预防性切号阈值（0=仅429触发，5=剩余<5%时切）
    #[serde(default)]
    pub proxy_threshold_weekly: u8,

    /// Free 账号保护线（0=不特殊处理，35=剩余<35%时切）
    #[serde(default)]
    pub proxy_free_guard: u8,

    /// 低于阈值时连进行中的会话也切走。默认 false：当前号仍承载活跃会话时以上下文为准，
    /// 不预切，等 429 再切，避免会话中途换号丢 prompt cache（下一轮全价重算上下文）。
    #[serde(default)]
    pub proxy_threshold_switch_active_sessions: bool,

    /// 切号时发送 macOS 系统通知
    #[serde(default)]
    pub notify_on_switch: bool,

    /// 切号模式：auto（代理开=热切，代理关=冷切）/ cold（强制冷切）
    /// 热切 = 只改 store.current + 失效代理缓存，不写 ~/.codex/auth.json
    #[serde(default = "default_switch_mode")]
    pub switch_mode: String,
    /// Prefer other eligible accounts; use the phone anchor as the last automatic fallback.
    #[serde(default = "default_true")]
    pub protect_session_anchor: bool,
    /// Automatic text routing never spends the phone anchor below this percent of
    /// any window, so Codex.app (which checks the anchor's own usage) stays usable.
    #[serde(default = "default_session_anchor_text_reserve")]
    pub session_anchor_text_reserve_percent: u8,

    /// 切号时注入消息到 Codex 对话（实验性）
    #[serde(default)]
    pub inject_switch_message: bool,

    /// 定时刷新账号额度
    #[serde(default)]
    pub quota_refresh_enabled: bool,

    /// 每个账号刷新间隔（分钟）
    #[serde(default = "default_quota_refresh_interval")]
    pub quota_refresh_interval: u32,

    /// 每轮刷新几个账号
    #[serde(default = "default_quota_refresh_batch")]
    pub quota_refresh_batch: u32,

    // ===== Remote Mode（private-lan 功能，LAN 代理 + token 中心化）=====
    /// 远程模式：off / server / client
    #[serde(default = "default_remote_mode")]
    pub remote_mode: String,

    /// server 模式下 HTTP API 绑定端口
    #[serde(default = "default_remote_server_port")]
    pub remote_server_port: u16,

    /// server 模式下 HTTP API 绑定地址 (e.g. "0.0.0.0")
    #[serde(default = "default_remote_server_bind")]
    pub remote_server_bind: String,

    /// client 模式下 Server 地址 (e.g. "http://192.168.2.14:18081")
    #[serde(default)]
    pub remote_server_url: String,

    /// client 模式下的回退地址（primary 不通时尝试），一般放 ZeroTier URL
    #[serde(default)]
    pub remote_server_url_fallback: String,

    /// 两端共用的认证密钥（X-Auth-Token 头）
    #[serde(default)]
    pub remote_shared_secret: String,

    /// Google Antigravity 独立当前账号。
    /// 与 AccountStore.current（Codex/OpenAI 当前账号）互不影响，也不写 ~/.codex/auth.json。
    #[serde(default)]
    pub current_antigravity_account_id: Option<String>,
    /// Native Relay current account, independently keyed by upstream model ID.
    #[serde(default)]
    pub current_relay_accounts: HashMap<String, String>,

    /// client 模式下，同步到 Server 时要跳过的 skill 目录名
    #[serde(default)]
    pub skills_sync_blacklist: Vec<String>,

    /// Opt-in Server → Client Skills mirror; directory and platform are resolved locally.
    #[serde(default)]
    pub skills_auto_pull: bool,

    /// solo 模式：心跳时自动把本机 current 对齐到 Server 的 current
    /// 关掉后允许两端 current 不一致；但手工一键同号仍可用。
    #[serde(default = "default_true")]
    pub solo_auto_sync_current: bool,

    /// SSE bootstrap 的缓冲字节上限（拦截 mid-stream 限额错误的窗口大小）。
    /// 正常请求几 KB 就过窗，配大点不会有副作用，反而能在慢启动模型上有更多嗅探机会。
    #[serde(default = "default_bootstrap_byte_cap")]
    pub proxy_bootstrap_byte_cap: usize,

    /// SSE bootstrap 的时间上限（毫秒）。配合 SSE keep-alive 心跳可以放心拉大。
    #[serde(default = "default_bootstrap_time_cap_ms")]
    pub proxy_bootstrap_time_cap_ms: u64,

    /// Relay 账号"切回来"：current 是 Relay 时遇到 401/429/quota 是否允许自动切到其它（订阅）号
    /// 默认 true —— Relay 出问题别卡死，可以救回订阅号
    #[serde(default = "default_true")]
    pub relay_auto_switch_out: bool,

    /// "切到 Relay"：自动选号 / 切号 / affinity 是否允许选中 Relay 作为目标
    /// 默认 false —— 用订阅号时不会偷偷把请求路由到 Relay 扣余额
    #[serde(default = "default_false")]
    pub relay_auto_switch_in: bool,

    /// 单号限流（见 account_limit.rs）：同一个号的在途数 / 每分钟新开数 / 最小间隔。默认关。
    #[serde(default = "default_false")]
    pub account_limit_enabled: bool,
    #[serde(default = "default_account_limit_max_concurrent")]
    pub account_limit_max_concurrent: u32,
    #[serde(default = "default_account_limit_per_minute")]
    pub account_limit_per_minute: u32,
    #[serde(default = "default_account_limit_min_gap_ms")]
    pub account_limit_min_gap_ms: u64,

    /// 席位分摊：没有绑定的新会话分到当前最闲的可轮换账号，之后粘住。默认关。
    #[serde(default = "default_false")]
    pub session_spread_enabled: bool,

    /// WS 遇到全局过载且尚无产出时，代理是否自己同号重发（最多 3 次）。默认开（兼容旧版 Codex）；
    /// 客户端都是新版 Codex 时可关，避免和客户端自己的重试叠加放大请求量。
    #[serde(default = "default_true")]
    pub ws_overload_resend: bool,

    /// 统一客户端指纹（见 client_identity.rs）：出站请求的 codex 设备号、系统、版本统一成
    /// Server 那台机器的实际值；client / solo 模式定时从 Server 同步。默认关。
    #[serde(default = "default_false")]
    pub client_identity_sync: bool,

    /// client 模式：HTTP 也走本机直连上游（跟 WS 同路），跳过 Server 转发；
    /// access_token 仍从 Server 拉。适合 Server 出口不稳但本机出口稳的场景。
    #[serde(default = "default_false")]
    pub client_direct_upstream: bool,

    /// client 模式：本机管 current 指针（不跟随 Server 的 /current）。
    /// 旧 `solo` 模式合并到 client + 此 flag = true。Server 端 current 不再被本机拉过来覆盖，
    /// 本机用户在 UI 里切的号是权威。disk 写 `~/.codex/auth.json` 也由本机自己写。
    #[serde(default = "default_false")]
    pub client_owns_current: bool,

    /// 并发统计里给对端 IP 起名（如 "192.168.2.29" → "3090"）；未配置时显示 IP，回环地址显示「本机」。
    #[serde(default)]
    pub concurrency_source_labels: HashMap<String, String>,
}

fn default_bootstrap_byte_cap() -> usize {
    32 * 1024
}

fn default_bootstrap_time_cap_ms() -> u64 {
    8000
}

fn default_theme_palette() -> String {
    "midnight".to_string()
}

fn default_primary_ide() -> String {
    "Windsurf".to_string()
}

fn default_refresh_interval() -> u32 {
    30
}

fn default_inactive_refresh_days() -> u32 {
    7
}

fn default_false() -> bool {
    false
}

fn default_account_limit_max_concurrent() -> u32 {
    3
}

fn default_account_limit_per_minute() -> u32 {
    10
}

fn default_account_limit_min_gap_ms() -> u64 {
    2000
}

fn default_true() -> bool {
    true
}

fn default_proxy_port() -> u16 {
    18080
}

fn default_quota_refresh_interval() -> u32 {
    5
}

fn default_quota_refresh_batch() -> u32 {
    1
}

fn default_remote_mode() -> String {
    "off".to_string()
}

fn default_session_anchor_text_reserve() -> u8 {
    3
}

fn default_switch_mode() -> String {
    "auto".to_string()
}

/// 决定本次切号是否使用热切：
/// - switch_mode="cold" 永远冷切
/// - switch_mode="auto"（默认）代理开=热切；代理关=冷切（热切此时没意义）
pub fn should_hot_switch(settings: &AppSettings, proxy_running: bool) -> bool {
    match settings.switch_mode.as_str() {
        "cold" => false,
        _ => proxy_running,
    }
}

/// remote_mode="client"：本机不持 token，读/切全走 Server
pub fn is_remote_client(mode: &str) -> bool {
    mode == "client"
}

/// remote_mode="solo"：本机自治但把 refresh/switch push 给 Server 做归档
pub fn is_remote_solo(mode: &str) -> bool {
    mode == "solo"
}

/// 需要把本机账号变更推给 Server 的模式（client 登录新号时也要推；solo 每次都推）
pub fn pushes_to_server(mode: &str) -> bool {
    matches!(mode, "client" | "solo")
}

/// solo 模式心跳间隔（秒）
pub const SOLO_HEARTBEAT_INTERVAL_SECS: u64 = 120;
/// solo 模式心跳在 Server 侧的 TTL（秒）。Server 超过这个时间没收到心跳 → 恢复保活
pub const SOLO_HEARTBEAT_TTL_SECS: i64 = 300;

fn default_remote_server_port() -> u16 {
    18081
}

fn default_remote_server_bind() -> String {
    "0.0.0.0".to_string()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_redeem_expiring_credits: false,
            priority_account_id: None,
            priority_revision: 0,
            auto_reload_ide: false,
            primary_ide: default_primary_ide(),
            use_pkill_restart: false,
            background_refresh: false,
            refresh_interval_minutes: default_refresh_interval(),
            inactive_refresh_days: default_inactive_refresh_days(),
            theme_palette: default_theme_palette(),
            allow_auto_switch_to_free: false,
            image_responses_fallback_enabled: false,
            proxy_enabled: false,
            proxy_port: default_proxy_port(),
            proxy_allow_lan: false,
            proxy_threshold_5h: 0,
            proxy_threshold_weekly: 0,
            proxy_free_guard: 0,
            proxy_threshold_switch_active_sessions: false,
            notify_on_switch: false,
            inject_switch_message: false,
            switch_mode: default_switch_mode(),
            protect_session_anchor: true,
            session_anchor_text_reserve_percent: default_session_anchor_text_reserve(),
            quota_refresh_enabled: false,
            quota_refresh_interval: default_quota_refresh_interval(),
            quota_refresh_batch: default_quota_refresh_batch(),
            remote_mode: default_remote_mode(),
            remote_server_port: default_remote_server_port(),
            remote_server_bind: default_remote_server_bind(),
            remote_server_url: String::new(),
            remote_server_url_fallback: String::new(),
            remote_shared_secret: String::new(),
            current_antigravity_account_id: None,
            current_relay_accounts: HashMap::new(),
            skills_sync_blacklist: Vec::new(),
            skills_auto_pull: false,
            solo_auto_sync_current: true,
            proxy_bootstrap_byte_cap: default_bootstrap_byte_cap(),
            proxy_bootstrap_time_cap_ms: default_bootstrap_time_cap_ms(),
            relay_auto_switch_out: true,
            relay_auto_switch_in: false,
            account_limit_enabled: false,
            account_limit_max_concurrent: default_account_limit_max_concurrent(),
            account_limit_per_minute: default_account_limit_per_minute(),
            account_limit_min_gap_ms: default_account_limit_min_gap_ms(),
            session_spread_enabled: false,
            ws_overload_resend: true,
            client_identity_sync: false,
            client_direct_upstream: false,
            client_owns_current: false,
            concurrency_source_labels: HashMap::new(),
        }
    }
}

/// 账号类型
///
/// `Legacy` = 旧 store 里没显式标注的账号；运行时按 `auth_json` 里的 token 前缀派生
/// （`eyJ...` JWT → ChatgptOauth；其它 → OpenaiKey）。新建账号必须显式给 kind。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    /// 旧账号未标注，运行时派生
    Legacy,
    /// ChatGPT 订阅 OAuth（access_token JWT）
    ChatgptOauth,
    /// 官方 OpenAI API key（sk-...，上游 api.openai.com）
    OpenaiKey,
    /// 第三方中转站（sk-...，上游 = relay_base_url）
    Relay,
    /// Google Antigravity OAuth（Gemini / Cloud Code Assist）
    ///
    /// 该类型不写入 `~/.codex/auth.json`；Codex 仍保持 OpenAI Provider 身份，
    /// 由代理根据模型路由到对应的 Antigravity 账号。
    AntigravityOauth,
}

impl Default for AccountKind {
    fn default() -> Self {
        Self::Legacy
    }
}

/// 单个账号信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    /// 唯一标识符
    pub id: String,
    /// 账号名称（用户自定义）
    pub name: String,
    /// auth.json 内容
    pub auth_json: serde_json::Value,
    /// OpenAI refresh_token (用于生成新的 auth_json)
    pub refresh_token: Option<String>,
    /// 创建时间
    pub created_at: DateTime<Utc>,
    /// 上次使用时间
    pub last_used: Option<DateTime<Utc>>,
    /// 备注
    pub notes: Option<String>,

    /// 用户手工维护的账号/订阅到期日（YYYY-MM-DD）。
    /// 与 OAuth access_token 的 expires_at 无关，主要用于月抛账号管理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_expires_at: Option<String>,

    /// 「周期保鲜」配置与运行状态。窗口跨过 reset_at 后，调度器可用该账号
    /// 发送一次最小 Codex 请求，让新的 5h / 7d 滚动窗口开始计时。
    #[serde(default)]
    pub window_priming: WindowPrimingState,
    /// 缓存的配额信息
    #[serde(default)]
    pub cached_quota: Option<CachedQuota>,

    /// 非活跃账号保活状态
    #[serde(default)]
    pub keepalive: KeepaliveState,

    /// 该账号是否已被 OpenAI 封禁
    #[serde(default)]
    pub is_banned: bool,

    /// 该账号授权是否已失效（需重新登录）
    #[serde(default)]
    pub is_token_invalid: bool,

    /// 该账号是否已登出
    #[serde(default)]
    pub is_logged_out: bool,

    /// 账号类型；默认 `Legacy` 由 `effective_kind()` 按 token 派生（向后兼容旧 store）
    #[serde(default)]
    pub kind: AccountKind,

    /// 中转站基址，仅 `Relay` 类型用，例 `"https://unity2.ai"`（不带尾斜杠）
    #[serde(default)]
    pub relay_base_url: Option<String>,

    /// 中转站主页 URL（展示/打开用，可选）
    #[serde(default)]
    pub relay_homepage: Option<String>,

    /// usage 拉取策略 preset 名（"openai_compat" 等内置 fetcher 名），None=不拉
    #[serde(default)]
    pub relay_usage_preset: Option<String>,

    /// Relay usage 专用网页登录凭证（MiMo Cookie、StepFun Oasis-Token 等控制台配额接口使用）。
    /// 不参与模型请求，只用于 `relay_usage_preset` 对应的配额 fetcher。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_usage_cookie: Option<String>,

    /// 中转站余额缓存
    #[serde(default)]
    pub relay_usage_cache: Option<RelayUsageCache>,

    /// 模型名映射：客户端发的 model（如 `gpt-5.5`）→ 中转站实际 model（如 `glm-5.1`）。
    /// 仅 Relay 类型生效；空映射 = 透传不替换。
    #[serde(default)]
    pub relay_model_map: Option<std::collections::HashMap<String, String>>,

    /// Relay 上游返回的原生模型目录。用于 Step Plan 等需要在 Codex 模型列表中
    /// 展示上游模型的 Chat Completions 套餐；空值表示尚未刷新。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_model_catalog: Vec<String>,

    /// 模型映射兜底：当 `relay_model_map` 不命中时统一替换成此值；None=透传。
    #[serde(default)]
    pub relay_model_fallback: Option<String>,

    /// Relay 上游协议：
    /// - `"responses"`（默认）—— 上游原生支持 codex `/v1/responses`（Unity2、ChatGPT、OpenAI key）
    /// - `"chat_completions"` —— 上游只懂 `/chat/completions`（GLM Coding Plan、通用 OpenAI 兼容）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_protocol: Option<String>,

    /// 业务分类（UI 过滤胶囊 + 标签用）：
    /// - `"aggregator"` —— 第三方聚合中转（基于 new-api / sub2api / CLIProxyAPI）
    /// - `"coding_plan"` —— 厂商自家 Coding Plan / Token Plan 订阅
    /// - `"third_party"` —— 厂商按量付费 API
    ///
    /// 老账号没这个字段；启动加载时按 `notes`（`from preset:<id>`）反推一次性 migrate。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_category: Option<String>,

    /// **手机锚（Codex.app 手机远程连接绑定）**
    ///
    /// 整个 store 强约束最多一个 `true`。设为 true 后：
    /// - `~/.codex/auth.json` 永远是这个号的 tokens（无视 `current` 是谁）
    /// - 切到非 anchor 账号时**不写盘**（避免把 anchor 的 chatgpt_account_id 替换掉
    ///   导致 Codex.app `/codex/remote/control/*` 鉴权 `account_user_id !==`
    ///   校验失败、手机 bridge 断线）
    /// - scheduler 独立 tick 后台保活，确保 anchor 的 access_token 永不过期
    ///
    /// 不参与跨机同步（每台 Mac 自己的 anchor 独立；Secure Enclave 设备私钥本就
    /// 绑死单机，跨机同步该字段无意义）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_session_anchor: bool,
    /// Automatic pools only; manual and strict routing remain explicit.
    #[serde(default = "default_true")]
    pub text_auto_switch_enabled: bool,
    #[serde(default = "default_true")]
    pub image_auto_switch_enabled: bool,
    #[serde(default)]
    pub routing_prefs_revision: u64,
    /// Team / Business 工作区显示名称（来自 `/backend-api/accounts/check`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    /// Team / Business 工作区角色（如 `account-owner` / `standard-user`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_role: Option<String>,
    /// 正常使用中被动观测到的连续空响应次数（HTTP 200 但 0 token / 无 response.completed）；
    /// 任一次正常回复后自动清零。
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub empty_response_streak: u32,
    /// 最近一次被动观测到空响应的时间戳（Unix 秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_empty_response_at: Option<i64>,
    /// 命中风控/过载后自动启用的上游路由覆盖（如 `"us_cr"` → `x-openai-account-routing-override: us_cr`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_override: Option<String>,
    /// 账号绑定的独立出口代理节点名（按节点名绑定，同邮箱下的多个号共用同一个节点；`None` 走默认 Clash Verge ChatGPT 节点）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_node: Option<String>,
    /// 连续通过独立出口节点连接失败的次数（SOCKS5/TCP/TLS 握手失败或节点不在 nodes.json）；
    /// 任一次通过该节点收到上游响应，或切换/清除 `proxy_node` 时自动清零。
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub proxy_error_streak: u32,
    /// 最近一次独立出口节点连接失败的时间戳（Unix 秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_proxy_error_at: Option<i64>,
    /// 最近一次独立出口节点连接失败的简短原因（供 UI tooltip 展示）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_proxy_error: Option<String>,
    /// 生图调度优先级（越大越优先；默认 0 = 普通，正数如 10 = 优先燃尽一次性/高风险号，负数如 -10 = 备用）
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub image_priority: i32,
    /// 单号生图硬并发上限（None 或 0 = 默认无硬上限，正数如 1/2/3 = 同时在途生图请求绝不超过该值，防低价区 Pro 触发降权）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_max_concurrency: Option<u32>,
    /// 独立生图池全部受限后，用本号文本额度（/responses image_generation）兜底出图的并发上限。
    /// None 或 0 = 本号不参与兜底；正数 = 参与兜底，同时在途兜底请求不超过该值。需同时打开全局
    /// `image_responses_fallback_enabled`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_text_fallback_max_concurrency: Option<u32>,
    /// true = 文本额度兜底不必等独立生图池全部用满，有空位时就与 /images 号并行分走请求。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub image_text_fallback_parallel: bool,
    /// 单号周限额保底百分比（None 或 0 = 不预留；如 10 = 周限额剩余 <= 10% 时自动暂停该号生图和常规切号，把最后 10% 留给网页端）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_weekly_left_pct: Option<u32>,
    /// 模型真伪检测的最近结论（见 `model_integrity`）；None = 从未检测
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_integrity: Option<crate::model_integrity::ModelIntegrity>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

impl Account {
    /// 取 `relay_protocol`，未设置时返回 `"responses"`。
    pub fn relay_protocol_or_default(&self) -> &str {
        self.relay_protocol.as_deref().unwrap_or("responses")
    }

    /// 解析有效 kind：`Legacy` 时按 token 前缀派生
    pub fn effective_kind(&self) -> AccountKind {
        match self.kind {
            AccountKind::Legacy => match AccountStore::extract_access_token(&self.auth_json) {
                Some(tok) if tok.starts_with("eyJ") => AccountKind::ChatgptOauth,
                Some(_) => AccountKind::OpenaiKey,
                None => AccountKind::OpenaiKey,
            },
            other => other,
        }
    }

    /// 是否走 ChatGPT 订阅那条路径（chatgpt.com/backend-api/codex）
    pub fn is_chatgpt_oauth(&self) -> bool {
        self.effective_kind() == AccountKind::ChatgptOauth
    }

    /// True when the account configures a weekly quota reserve (`min_weekly_left_pct > 0`)
    /// and its active (not yet reset) weekly remaining percentage is at or below that reserve.
    pub fn weekly_reserve_reached(&self, now: i64) -> bool {
        let Some(min_pct) = self.min_weekly_left_pct.filter(|&v| v > 0) else {
            return false;
        };
        let Some(q) = self.cached_quota.as_ref() else {
            return false;
        };
        // Dual-window accounts (5h + 7d): weekly quota is in `weekly_left` / `weekly_reset_at`.
        if let Some(reset_at) = q.weekly_reset_at {
            return reset_at > now && q.weekly_left <= min_pct as f64;
        }
        // Single-window weekly Pro (primary_window_seconds >= 3 days, e.g. 604800s):
        // weekly quota is stored in `five_hour_left` / `five_hour_reset_at`.
        let is_weekly_primary = q.primary_window_seconds.is_some_and(|s| s >= 3 * 86400)
            || q.five_hour_label.contains("周");
        if is_weekly_primary {
            let active = q.five_hour_reset_at.is_none_or(|reset_at| reset_at > now);
            return active && q.five_hour_left <= min_pct as f64;
        }
        false
    }

    /// 是否中转站账号
    pub fn is_relay(&self) -> bool {
        self.effective_kind() == AccountKind::Relay
    }

    /// 是否 Google Antigravity OAuth 账号。
    pub fn is_antigravity_oauth(&self) -> bool {
        self.effective_kind() == AccountKind::AntigravityOauth
    }

    /// 是否由 OpenAI/Codex 账号流程管理（可写入 Codex auth、查询 OpenAI quota）。
    pub fn is_openai_account(&self) -> bool {
        matches!(
            self.effective_kind(),
            AccountKind::Legacy | AccountKind::ChatgptOauth | AccountKind::OpenaiKey
        )
    }

    /// 把账号转成 codex 认识的 auth.json schema。
    ///
    /// 关键差异：
    /// - **ChatGPT 订阅号 / OAuth**: 整个 auth_json 原样写出（含 tokens.id_token /
    ///   refresh_token / access_token / expires_at），codex 走 Chatgpt OAuth 路径。
    /// - **Relay 中转账号**: 写 ApiKey 模式 schema —— `{"OPENAI_API_KEY": "<key>"}`，
    ///   不带 tokens 块。codex 源码 `AuthDotJson::resolved_mode()` 看到
    ///   `openai_api_key.is_some()` 就走 ApiKey 分支，跳过 id_token / refresh_token
    ///   校验，也不会主动去 https://auth.openai.com/oauth/token 撞 refresh。
    ///
    /// 这个改动修了 codex 0.130 升级后 Relay 当前号 codex.app 报"missing field id_token"
    /// 的 bug —— 老 schema 用的 tokens 块没填这俩字段，新版反序列化失败。
    pub fn to_codex_auth_value(&self) -> serde_json::Value {
        if self.is_relay() {
            // Relay 的 api_key 历史上存在 auth_json.tokens.access_token；新代码也写在那里。
            let api_key = self
                .auth_json
                .pointer("/tokens/access_token")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            serde_json::json!({
                "OPENAI_API_KEY": api_key,
            })
        } else {
            self.auth_json.clone()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeepaliveState {
    /// 是否允许调度器为该账号执行“非活跃保活刷新”
    #[serde(default = "default_true")]
    pub inactive_refresh_enabled: bool,
    /// 最近一次保活尝试时间
    #[serde(default)]
    pub last_attempt_at: Option<DateTime<Utc>>,
    /// 最近一次保活成功时间
    #[serde(default)]
    pub last_success_at: Option<DateTime<Utc>>,
    /// 最近一次保活错误
    #[serde(default)]
    pub last_error: Option<String>,
}

/// 5 小时 / 7 天额度窗口「周期保鲜」。
///
/// `last_*_reset_at` 记录的是“触发本次开窗的旧窗口 reset_at”，用于跨重启去重；
/// 它不是新窗口的结束时间。成功开窗后调度器会重新读取 usage，新的倒计时仍存入
/// `cached_quota`。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct WindowPrimingState {
    /// 用户是否显式配置过。false 表示沿用系统默认：订阅号自动管理。
    #[serde(default)]
    pub configured: bool,
    #[serde(default)]
    pub five_hour_enabled: bool,
    #[serde(default)]
    pub weekly_enabled: bool,
    /// 开启功能时若目标窗口没有 reset_at（UI 显示 N/A），生成一次性启动事件。
    #[serde(default)]
    pub bootstrap_request_id: Option<String>,
    #[serde(default)]
    pub last_bootstrap_request_id: Option<String>,
    #[serde(default)]
    pub last_five_hour_reset_at: Option<i64>,
    #[serde(default)]
    pub last_weekly_reset_at: Option<i64>,
    #[serde(default)]
    pub last_attempt_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_success_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl WindowPrimingState {
    pub fn enabled(&self) -> bool {
        self.five_hour_enabled || self.weekly_enabled
    }

    /// 合并 Server 已经执行过的运行时水位。开关仍以 `self`（最新客户端配置）为准，
    /// 但 reset_at/时间戳只能前进，避免旧 client 覆盖后重复发送模型请求。
    pub fn merge_runtime_watermarks_from(&mut self, previous: &Self) {
        self.last_five_hour_reset_at = self
            .last_five_hour_reset_at
            .max(previous.last_five_hour_reset_at);
        self.last_weekly_reset_at = self.last_weekly_reset_at.max(previous.last_weekly_reset_at);

        let incoming_attempt = self.last_attempt_at;
        let previous_attempt = previous.last_attempt_at;
        if previous_attempt >= incoming_attempt && previous.last_error.is_some() {
            self.last_error = previous.last_error.clone();
        }
        if previous_attempt >= incoming_attempt && previous.last_bootstrap_request_id.is_some() {
            self.last_bootstrap_request_id = previous.last_bootstrap_request_id.clone();
        }
        self.last_attempt_at = incoming_attempt.max(previous_attempt);
        self.last_success_at = self.last_success_at.max(previous.last_success_at);
    }
}

impl Default for KeepaliveState {
    fn default() -> Self {
        Self {
            inactive_refresh_enabled: true,
            last_attempt_at: None,
            last_success_at: None,
            last_error: None,
        }
    }
}

/// 中转站账号的余额缓存（与 `CachedQuota` 平行；语义上一个是 USD 余额，一个是 5h+周窗口）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayUsageCache {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<RelayQuotaWindow>,
    /// 剩余额度（原始数值；单位看 `unit`）
    pub remaining: f64,
    /// 单位字符串（"USD" / "CNY" / "USDcent" / "tokens" 等，由上游决定）
    pub unit: String,
    /// 上游报告的账号是否仍然可用
    pub is_active: bool,
    /// 下次重置时间（Unix 秒；GLM 端是 nextResetTime/1000；None=无重置概念）
    #[serde(default)]
    pub next_reset_at: Option<i64>,
    /// 抓取时刻
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayQuotaWindow {
    pub label: String,
    pub remaining_percent: Option<f64>,
    pub reset_at: Option<i64>,
}

/// 缓存的配额信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedQuota {
    #[serde(default)]
    pub desktop_gate: Option<crate::usage::DesktopUsageGate>,
    pub five_hour_left: f64,
    pub five_hour_reset: String,
    pub five_hour_reset_at: Option<i64>,
    #[serde(default)]
    pub primary_window_seconds: Option<i64>,
    #[serde(default = "default_five_hour_label")]
    pub five_hour_label: String,
    pub weekly_left: f64,
    pub weekly_reset: String,
    pub weekly_reset_at: Option<i64>,
    #[serde(default)]
    pub secondary_window_seconds: Option<i64>,
    #[serde(default = "default_weekly_label")]
    pub weekly_label: String,
    pub plan_type: String,
    #[serde(default = "default_true")]
    pub is_valid_for_cli: bool,
    /// ChatGPT credits.balance。None = 上游未返回，不能当作 0。
    #[serde(default)]
    pub credits_balance: Option<f64>,
    /// 上游是否声明该账号存在额度字段/能力。
    #[serde(default)]
    pub has_credits: bool,
    /// 主动重置次数（rate_limit_reset_credits.available_count）。老数据无此字段
    #[serde(default)]
    pub reset_credits: Option<i32>,
    /// Spark 独立限额窗口（仅有 Spark 的号；老数据/free=None）
    #[serde(default)]
    pub spark: Option<crate::usage::SparkWindows>,
    /// Luna Reserve 独立限额（老数据无此字段）。
    #[serde(default)]
    pub luna_reserve: Option<crate::usage::LunaReserveWindow>,
    pub updated_at: DateTime<Utc>,
}

impl CachedQuota {
    /// 与旧版 Server 同步时，旧 payload 没有 credits 字段；保留本机已有的
    /// 最后一次明确查询结果，避免后台同步把余额降级成 unknown。明确返回
    /// `Some(0)` 时不保留旧值。
    pub fn preserve_credits_from(&mut self, previous: &CachedQuota) {
        if self.credits_balance.is_none() {
            self.credits_balance = previous.credits_balance;
            self.has_credits = self.has_credits || previous.has_credits;
        }
    }

    /// 只有明确拿到正数余额时，才把账号视为可用余额号。
    pub fn has_spendable_credits(&self) -> bool {
        self.credits_balance
            .is_some_and(|balance| balance.is_finite() && balance > 0.0)
    }

    /// 套餐窗口仍可用；free/unknown 没有可靠周窗口时只看主窗口。
    pub fn has_rate_limit_quota(&self) -> bool {
        if self
            .desktop_gate
            .as_ref()
            .is_some_and(crate::usage::DesktopUsageGate::workspace_blocked)
        {
            return false;
        }
        let plan = self.plan_type.to_lowercase();
        let is_free = plan == "free" || plan == "unknown";
        if is_free {
            self.five_hour_left > 0.0
        } else {
            self.five_hour_left > 0.0 && self.weekly_left > 0.0
        }
    }

    pub fn has_usable_quota(&self) -> bool {
        if self
            .desktop_gate
            .as_ref()
            .is_some_and(crate::usage::DesktopUsageGate::workspace_blocked)
        {
            return false;
        }
        self.has_rate_limit_quota() || self.has_spendable_credits()
    }

    /// 同 `has_rate_limit_quota`，但把「reset_at 已过、缓存抓取早于 reset_at」的耗尽窗口
    /// 视为已恢复：优先号到点即可切回，不必等下一轮额度轮询。若上游仍限流，429 会
    /// 把它打进冷却并回退其它账号。
    pub fn has_rate_limit_quota_at(&self, now: i64) -> bool {
        if self
            .desktop_gate
            .as_ref()
            .is_some_and(crate::usage::DesktopUsageGate::workspace_blocked)
        {
            return false;
        }
        let fetched = self.updated_at.timestamp();
        let refilled = |left: f64, reset_at: Option<i64>| {
            left > 0.0 || reset_at.is_some_and(|at| at <= now && fetched < at)
        };
        let plan = self.plan_type.to_lowercase();
        let five_ok = refilled(self.five_hour_left, self.five_hour_reset_at);
        if plan == "free" || plan == "unknown" {
            five_ok
        } else {
            five_ok && refilled(self.weekly_left, self.weekly_reset_at)
        }
    }
}

fn default_five_hour_label() -> String {
    "5H 限额".to_string()
}

fn default_weekly_label() -> String {
    "周限额".to_string()
}

/// 账号存储结构
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountStore {
    /// 所有账号
    pub accounts: HashMap<String, Account>,
    /// 当前激活的账号 ID
    pub current: Option<String>,
    /// 版本号（用于迁移）
    pub version: u32,
    /// 全局设置
    #[serde(default)]
    pub settings: AppSettings,
}

#[cfg(unix)]
fn ensure_private_file_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o600);
    fs::set_permissions(path, perms).map_err(|e| format!("设置文件权限失败: {}", e))
}

#[cfg(not(unix))]
fn ensure_private_file_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn ensure_private_dir_permissions(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o700);
    fs::set_permissions(path, perms).map_err(|e| format!("设置目录权限失败: {}", e))
}

#[cfg(not(unix))]
fn ensure_private_dir_permissions(_path: &Path) -> Result<(), String> {
    Ok(())
}

// Never truncate live settings or routes on ENOSPC. Sync the private copy
// before replacing the old file, including errors deferred until sync_all.
pub(crate) fn replace_config(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|e| e.to_string())?;
    let result = file.write_all(content.as_bytes()).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = result.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(tmp);
        return Err(error.to_string());
    }
    Ok(())
}

fn write_text_secure(path: &Path, content: &str) -> Result<(), String> {
    fs::write(path, content).map_err(|e| format!("写入文件失败: {}", e))?;
    ensure_private_file_permissions(path)?;
    Ok(())
}

fn codex_switcher_home_dir() -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("CODEX_SWITCHER_TEST_HOME") {
        return PathBuf::from(path);
    }

    // 单测绝不能落到真实 home：曾有测试切号时覆盖了 ~/.codex/auth.json。
    #[cfg(test)]
    return std::env::temp_dir().join(format!("codex-switcher-test-home-{}", std::process::id()));

    #[allow(unreachable_code)]
    dirs::home_dir().expect("无法获取用户目录")
}

/// In client/solo mode the Server is the only one allowed to rotate refresh tokens. They are
/// single-use, so a codex that refreshes from `~/.codex/auth.json` would log the Server out.
static SERVER_OWNS_REFRESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// codex needs the field present; with a live access token it never uses it. The client sync
/// loop rewrites the file with the Server's latest access token well before it expires.
fn withhold_disk_refresh_token(auth: &mut Value) {
    if let Some(rt) = auth.pointer_mut("/tokens/refresh_token") {
        *rt = "".into();
    }
    if let Some(obj) = auth.as_object_mut() {
        obj.remove("refresh_token");
    }
}

impl AccountStore {
    /// 配置文件路径
    pub fn config_path() -> PathBuf {
        codex_switcher_home_dir()
            .join(".codex-switcher")
            .join("accounts.json")
    }

    /// Codex auth.json 路径
    pub fn codex_auth_path() -> PathBuf {
        codex_switcher_home_dir().join(".codex").join("auth.json")
    }

    /// 加载账号存储
    pub fn load() -> Self {
        let path = Self::config_path();
        let mut store = if path.exists() {
            let content = fs::read_to_string(&path).unwrap_or_default();
            match serde_json::from_str::<Self>(&content) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("[AccountStore] 关键错误：无法解析 accounts.json ({}). \n内容可能损坏，为保护数据已回退到内存状态。错误内容：{}", path.display(), e);
                    Self::default()
                }
            }
        } else {
            Self::default()
        };

        if store.backfill_refresh_tokens() {
            let _ = store.save();
        }
        // 注意：promote_legacy_to_relay 必须先于 migrate_relay_category 跑。
        // 后者只在 kind==Relay 时填 relay_category，所以要先把 legacy promote 上去。
        if store.promote_legacy_to_relay_by_notes() {
            let _ = store.save();
        }
        if store.migrate_glm_usage_preset() {
            let _ = store.save();
        }
        if store.migrate_stepfun_plan_native_models() {
            let _ = store.save();
        }
        if store.migrate_mimo_plan_manage_homepage() {
            let _ = store.save();
        }
        if store.migrate_relay_category() {
            let _ = store.save();
        }
        if store.migrate_clear_relay_token_invalid() {
            let _ = store.save();
        }
        if store.migrate_solo_into_client() {
            let _ = store.save();
        }
        if store.ensure_current_antigravity_account() {
            let _ = store.save();
        }
        if crate::relay_catalog::ensure_currents(&mut store) {
            let _ = store.save();
        }
        store.publish_refresh_owner();
        crate::proxy_nodes::sync_account_bindings(&store.accounts);

        store
    }

    /// 一次性迁移：旧 `remote_mode == "solo"` 合并到 `client + client_owns_current=true`。
    /// 原因：solo 跟 client（开 `client_direct_upstream`）的差异只剩下"本机管 current"。
    /// 把这条做成 flag，模式从 4 个（off/server/client/solo）收敛到 3 个。
    /// 老用户无感升级 —— 行为完全等价。
    fn migrate_solo_into_client(&mut self) -> bool {
        if self.settings.remote_mode == "solo" {
            self.settings.remote_mode = "client".to_string();
            self.settings.client_owns_current = true;
            // solo 历来本机直连上游，没显式开 client_direct_upstream 的也补上
            self.settings.client_direct_upstream = true;
            println!(
                "[Migration] remote_mode: solo → client (+ client_owns_current + client_direct_upstream)"
            );
            true
        } else {
            false
        }
    }

    /// Manual Google selection never writes Codex auth or changes its current pointer.
    pub fn switch_antigravity_to(&mut self, id: &str) -> Result<(), String> {
        let account = self.accounts.get(id).ok_or("Google 账号不存在")?;
        if !account.is_antigravity_oauth() {
            return Err("只能选择 Google Antigravity 账号".to_string());
        }
        if account.is_banned || account.is_logged_out || account.is_token_invalid {
            return Err("Google 账号不可用，请先重新授权".to_string());
        }
        self.settings.current_antigravity_account_id = Some(id.to_string());
        Ok(())
    }

    /// 保证 Google 当前号指向一个现存的 Antigravity 账号；升级旧配置时自动补首个号。
    pub fn ensure_current_antigravity_account(&mut self) -> bool {
        let current_is_valid = self
            .settings
            .current_antigravity_account_id
            .as_deref()
            .and_then(|id| self.accounts.get(id))
            .map(Account::is_antigravity_oauth)
            .unwrap_or(false);
        if current_is_valid {
            return false;
        }
        let next = self
            .accounts
            .values()
            .filter(|account| account.is_antigravity_oauth())
            .min_by_key(|account| account.created_at)
            .map(|account| account.id.clone());
        if self.settings.current_antigravity_account_id == next {
            return false;
        }
        self.settings.current_antigravity_account_id = next;
        true
    }

    pub fn adopt_antigravity_after_success(
        &mut self,
        id: &str,
        selected_at_start: Option<&str>,
    ) -> bool {
        if self.settings.current_antigravity_account_id.as_deref() != selected_at_start
            || selected_at_start == Some(id)
            || !self
                .accounts
                .get(id)
                .map(Account::is_antigravity_oauth)
                .unwrap_or(false)
        {
            return false;
        }
        self.settings.current_antigravity_account_id = Some(id.to_string());
        true
    }

    /// 一次性迁移：把"老 legacy 账号但其实是 Relay"的记录升级到 `kind = Relay`。
    ///
    /// 历史背景：早期 add_relay_account 把 kind 留作默认 Legacy，效果上看 UI badge
    /// 通过 `effective_kind()` 派生（token "eyJ..." → ChatGPT，"sk-..." → OpenaiKey）
    /// —— 对 DeepSeek/FreeModel 这种 sk-/fe- 开头的 Relay token，UI 会把它们
    /// 标成 "API"，并且 `migrate_relay_category` 跳过它们（只看 kind==Relay）。
    ///
    /// 识别条件（保守）：legacy + 有 `from preset:<id>` notes，preset id 对得上
    /// 一个已知的 Relay preset。这种几乎确定是当时 add_relay_account 留下的。
    /// 顺便填上 relay_base_url / relay_protocol / relay_model_map 等基本信息，
    /// migrate_relay_category 再补 category。
    fn promote_legacy_to_relay_by_notes(&mut self) -> bool {
        // (preset_id, base_url, relay_protocol, fallback_model)
        // 跟 src/data/relay_presets.ts 对齐，覆盖 0.5.30 之前可能没被标 Relay 的 preset。
        // 这里只填路由必要字段；详细的 model_map 留给运行时（UI 修过的也尊重）。
        const KNOWN_RELAY_PRESETS: &[(&str, &str, &str, &str)] = &[
            (
                "deepseek_api",
                "https://api.deepseek.com/v1",
                "chat_completions",
                "deepseek-v4-pro",
            ),
            (
                "moonshot_kimi",
                "https://api.moonshot.cn/v1",
                "chat_completions",
                "kimi-k2-turbo-preview",
            ),
            (
                "minimax_api",
                "https://api.minimaxi.com/v1",
                "chat_completions",
                "MiniMax-M2",
            ),
            (
                "alibaba_dashscope",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "chat_completions",
                "qwen-max",
            ),
            (
                "tencent_hunyuan",
                "https://api.hunyuan.cloud.tencent.com/v1",
                "chat_completions",
                "hunyuan-large",
            ),
            (
                "baidu_qianfan",
                "https://qianfan.baidubce.com/v2",
                "chat_completions",
                "ernie-4.5-turbo-128k",
            ),
            (
                "fireworks_ai",
                "https://api.fireworks.ai/inference/v1",
                "chat_completions",
                "accounts/fireworks/models/kimi-k2-instruct",
            ),
            (
                "stepfun_plan",
                "https://api.stepfun.com/step_plan/v1",
                "chat_completions",
                "step-5-preview",
            ),
            (
                "stepfun_step",
                "https://api.stepfun.com/v1",
                "chat_completions",
                "step-2-16k",
            ),
            (
                "openrouter",
                "https://openrouter.ai/api/v1",
                "chat_completions",
                "anthropic/claude-3.5-sonnet",
            ),
            (
                "volcengine_ark",
                "https://ark.cn-beijing.volces.com/api/v3",
                "chat_completions",
                "doubao-pro-32k",
            ),
            (
                "ucloud_modelverse",
                "https://api.modelverse.cn/v1",
                "chat_completions",
                "deepseek-v3.1",
            ),
            (
                "glm",
                "https://open.bigmodel.cn/api/paas/v4",
                "chat_completions",
                "glm-5.1",
            ),
            (
                "glm_coding",
                "https://open.bigmodel.cn/api/coding/paas/v4",
                "chat_completions",
                "glm-5.1",
            ),
            (
                "mimo_token_plan_sgp",
                "https://token-plan-sgp.xiaomimimo.com/v1",
                "chat_completions",
                "mimo-v2.5-pro",
            ),
            (
                "mimo_api_pay",
                "https://api.xiaomimimo.com/v1",
                "chat_completions",
                "mimo-v2.5-pro",
            ),
            ("generic_responses_relay", "", "responses", ""),
            ("aiberm", "", "responses", ""),
            ("whatai", "", "responses", ""),
            (
                "modelscope",
                "https://api-inference.modelscope.cn/v1",
                "chat_completions",
                "Qwen/Qwen2.5-72B-Instruct",
            ),
            ("freemodel", "https://api.freemodel.dev", "responses", ""),
        ];
        let mut changed = false;
        for acc in self.accounts.values_mut() {
            if !matches!(acc.kind, AccountKind::Legacy) {
                continue;
            }
            // 识别 preset id：notes 形如 "from preset:deepseek_api"
            let preset_id: Option<String> = acc
                .notes
                .as_deref()
                .and_then(|n| n.split("from preset:").nth(1))
                .map(|s| s.trim().split_whitespace().next().unwrap_or("").to_string())
                .filter(|s| !s.is_empty());
            let Some(pid) = preset_id else { continue };
            let Some((_, base, protocol, fallback)) =
                KNOWN_RELAY_PRESETS.iter().find(|(id, _, _, _)| *id == pid)
            else {
                continue;
            };
            // 升级 kind
            acc.kind = AccountKind::Relay;
            // 只在字段缺失时填，绝不覆盖用户改过的设置
            if acc.relay_base_url.is_none() && !base.is_empty() {
                acc.relay_base_url = Some(base.to_string());
            }
            if acc.relay_protocol.is_none() {
                acc.relay_protocol = Some(protocol.to_string());
            }
            if acc.relay_model_fallback.is_none() && !fallback.is_empty() {
                acc.relay_model_fallback = Some(fallback.to_string());
            }
            println!(
                "[Migration] legacy → relay：{} (preset={}, base={})",
                acc.name, pid, base
            );
            changed = true;
        }
        changed
    }

    /// 一次性迁移：清掉所有 Relay 账号的 `is_token_invalid` 标记。
    /// 0.5.29 之前的版本有 bug：proxy.rs 在 Relay 上游返回 401 时也会跑
    /// `silent_refresh`，但 Relay 用静态 API Key 没有 refresh_token →
    /// `SilentRefreshOutcome::NoRefreshToken` → 误标 `is_token_invalid` →
    /// UI 显示"过期"，永远不会被自动清掉。
    /// 0.5.30 修了 proxy.rs 跳过 Relay 的 silent_refresh，这里把历史误标清掉。
    fn migrate_clear_relay_token_invalid(&mut self) -> bool {
        let mut changed = false;
        for acc in self.accounts.values_mut() {
            if matches!(acc.kind, AccountKind::Relay) && acc.is_token_invalid {
                acc.is_token_invalid = false;
                changed = true;
                println!(
                    "[Migration] Relay 账号 {} 清除误标的 is_token_invalid",
                    acc.name
                );
            }
        }
        changed
    }

    /// 一次性迁移：给老的 Relay 账号填上 `relay_category`。
    /// 优先按 `notes` 里的 `from preset:<id>` 反查 preset id，否则按 base_url 启发式判断。
    /// 不能识别的 fallback 到 `"aggregator"`（最保守的语义）。
    fn migrate_relay_category(&mut self) -> bool {
        let mut changed = false;
        for acc in self.accounts.values_mut() {
            if !matches!(acc.kind, AccountKind::Relay) {
                continue;
            }
            if acc.relay_category.is_some() {
                continue;
            }
            // 先看 notes 里的 from preset:<id>
            let preset_id = acc
                .notes
                .as_deref()
                .and_then(|n| n.split("from preset:").nth(1))
                .map(|s| s.trim().split_whitespace().next().unwrap_or("").to_string());
            // base_url 启发判 coding_plan（用户可能改过 preset 之后的 base，
            // 比如 preset=glm 但实际 base 改成了 coding/paas/v4）。
            // 这条 override 优先级最高。
            let base = acc.relay_base_url.as_deref().unwrap_or("").to_lowercase();
            let base_says_coding_plan = base.contains("xiaomimimo.com")
                || base.contains("bigmodel.cn/api/coding")
                || base.contains("token-plan")
                || base.contains("stepfun.com/step_plan");

            let category = if base_says_coding_plan {
                "coding_plan"
            } else {
                match preset_id.as_deref() {
                    Some("glm_coding")
                    | Some("mimo_token_plan_sgp")
                    | Some("stepfun_plan")
                    | Some("volcengine_ark")
                    | Some("ucloud_modelverse") => "coding_plan",
                    Some("generic_responses_relay") | Some("freemodel") | Some("custom") => {
                        "aggregator"
                    }
                    Some("glm")
                    | Some("deepseek_api")
                    | Some("moonshot_kimi")
                    | Some("minimax_api")
                    | Some("alibaba_dashscope")
                    | Some("tencent_hunyuan")
                    | Some("baidu_qianfan")
                    | Some("fireworks_ai")
                    | Some("stepfun_step")
                    | Some("openrouter") => "third_party",
                    _ => {
                        if base.contains("bigmodel.cn")
                            || base.contains("deepseek.com")
                            || base.contains("moonshot")
                            || base.contains("minimax")
                            || base.contains("dashscope")
                            || base.contains("volces.com")
                            || base.contains("hunyuan")
                            || base.contains("baidubce")
                            || base.contains("fireworks.ai")
                            || base.contains("stepfun")
                            || base.contains("openrouter")
                        {
                            "third_party"
                        } else {
                            "aggregator"
                        }
                    }
                }
            };
            acc.relay_category = Some(category.to_string());
            changed = true;
            println!(
                "[Migration] Relay 账号 {} category → {}",
                acc.name, category
            );
        }
        changed
    }

    /// 一次性迁移：旧 MiMo preset 的 homepage 曾指向 token-plan-sgp docs。
    /// 账号名点击应进入订阅管理页，方便查看 Token Plan 并复制配额 Cookie。
    fn migrate_mimo_plan_manage_homepage(&mut self) -> bool {
        let mut changed = false;
        for acc in self.accounts.values_mut() {
            if !matches!(acc.kind, AccountKind::Relay) {
                continue;
            }
            let haystack = format!(
                "{} {} {} {}",
                acc.name,
                acc.relay_base_url.as_deref().unwrap_or(""),
                acc.relay_homepage.as_deref().unwrap_or(""),
                acc.relay_usage_preset.as_deref().unwrap_or("")
            )
            .to_lowercase();
            if !(haystack.contains("mimo") || haystack.contains("xiaomimimo")) {
                continue;
            }
            let target = "https://platform.xiaomimimo.com/console/plan-manage".to_string();
            if acc.relay_homepage.as_deref() != Some(target.as_str()) {
                acc.relay_homepage = Some(target);
                changed = true;
                println!("[Migration] MiMo 账号 {} homepage → plan-manage", acc.name);
            }
        }
        changed
    }

    /// 一次性迁移：把已导入的 GLM 账号（base_url 含 `bigmodel.cn`）的
    /// `relay_usage_preset` 从 `openai_compat` 改成 `glm_zhipu`，并补上 model 映射兜底
    /// （codex 端发的 gpt-* 模型 GLM 不认识，需要替换成 glm-* 系列）。
    fn migrate_glm_usage_preset(&mut self) -> bool {
        let mut changed = false;
        for acc in self.accounts.values_mut() {
            if !matches!(acc.kind, AccountKind::Relay) {
                continue;
            }
            let base = acc.relay_base_url.as_deref().unwrap_or("");
            if !base.contains("bigmodel.cn") {
                continue;
            }
            if acc.relay_usage_preset.as_deref() == Some("openai_compat") {
                acc.relay_usage_preset = Some("glm_zhipu".to_string());
                acc.relay_usage_cache = None; // 清掉旧错值
                changed = true;
                println!(
                    "[Migration] GLM 账号 {} usage_preset: openai_compat → glm_zhipu",
                    acc.name
                );
            }
            // 补默认模型映射：旧版本没这个字段，导致 codex 发 gpt-5.5 → GLM 直接 404
            if acc.relay_model_fallback.is_none() && acc.relay_model_map.is_none() {
                acc.relay_model_fallback = Some("glm-5.1".to_string());
                changed = true;
                println!(
                    "[Migration] GLM 账号 {} 补默认 model_fallback=glm-5.1",
                    acc.name
                );
            }
        }
        changed
    }

    /// 一次性迁移：Step Plan 改为直接使用官方 `/models` 返回的原生模型。
    /// 旧版预设曾把 gpt-* 写入 relay_model_map / relay_model_fallback，
    /// 会导致用户选中的 step-* 模型再次被强制改回固定模型。
    fn migrate_stepfun_plan_native_models(&mut self) -> bool {
        let mut changed = false;
        for acc in self.accounts.values_mut() {
            if !matches!(acc.kind, AccountKind::Relay) {
                continue;
            }
            let is_stepfun_plan = acc.relay_usage_preset.as_deref() == Some("stepfun_plan")
                || acc
                    .relay_base_url
                    .as_deref()
                    .is_some_and(|base| base.contains("stepfun.com/step_plan"));
            if !is_stepfun_plan {
                continue;
            }
            let mut account_changed = false;
            if acc.relay_model_map.take().is_some() {
                account_changed = true;
            }
            if acc.relay_model_fallback.take().is_some() {
                account_changed = true;
            }
            if account_changed {
                changed = true;
                println!(
                    "[Migration] StepFun Step Plan 账号 {} 改为使用官方原生模型列表",
                    acc.name
                );
            }
        }
        changed
    }

    /// 保存账号存储
    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path();

        // 确保目录存在
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
            ensure_private_dir_permissions(parent)?;
        }

        let content =
            serde_json::to_string_pretty(self).map_err(|e| format!("序列化失败: {}", e))?;

        replace_config(&path, &content)?;
        self.publish_refresh_owner();
        crate::proxy_nodes::sync_account_bindings(&self.accounts);

        Ok(())
    }

    fn publish_refresh_owner(&self) {
        let server_owns = matches!(self.settings.remote_mode.as_str(), "client" | "solo");
        SERVER_OWNS_REFRESH.store(server_owns, std::sync::atomic::Ordering::Relaxed);
    }

    /// 读取当前 Codex auth.json
    pub fn read_codex_auth() -> Result<serde_json::Value, String> {
        let path = Self::codex_auth_path();
        if !path.exists() {
            return Err("未找到 Codex auth.json，请先登录 Codex".to_string());
        }

        let content =
            fs::read_to_string(&path).map_err(|e| format!("读取 auth.json 失败: {}", e))?;

        serde_json::from_str(&content).map_err(|e| format!("解析 auth.json 失败: {}", e))
    }

    /// 写入 Codex auth.json，`expires_at` 跟随 access_token JWT 的真实 `exp` claim
    /// （而不是历史上撒谎成 +24h 的做法）。
    ///
    /// **为什么不撒谎了**：实测 openai/codex 源码 `codex-rs/login/src/token_data.rs::parse_jwt_expiration`，
    /// codex CLI 决定是否 refresh 时**只解 JWT exp claim**，不读 auth.json 的 `expires_at` 字段。
    /// 我们撒谎 expires_at 对 codex 完全无效。
    ///
    /// **现在的策略**：rt 旋转的单写者依旧是 codex-switcher（Server 端走 `refresh_access_token_locked`
    /// 串行化）。每次 Server rotate 完都把新 token 立刻写盘 → codex CLI 下次读到的 JWT
    /// 都是新鲜的（真实 exp ≈ 240h / 10 天） → codex CLI 在那 10 天内永远不需要自刷。
    /// 只要 Server 在 10 天窗口里至少成功 rotate 一次（实际几乎每小时都有 proxy 调用），
    /// codex 永远不会撞 race。
    ///
    /// 函数名保留 `_extended_expiry` 兼容老调用点；语义已变成"写真实 exp"。
    pub fn write_codex_auth_extended_expiry(auth: &serde_json::Value) -> Result<(), String> {
        let mut patched = auth.clone();
        if let Some(real_exp_iso) = extract_access_token_jwt_exp_iso(&patched) {
            if let Some(tokens) = patched.get_mut("tokens").and_then(|t| t.as_object_mut()) {
                tokens.insert(
                    "expires_at".to_string(),
                    serde_json::Value::String(real_exp_iso),
                );
            }
        }
        // 如果 JWT 解不出 exp（畸形 token），就保留调用方传进来的 expires_at 不动，
        // 不再写撒谎值 —— 兜底交给 codex 自己的 JWT exp 检查。
        Self::write_codex_auth(&patched)
    }

    /// 防御性归一化：检测到 Relay 风格 auth_json（tokens.account_id 以 "relay:" 开头）
    /// 时，自动转成 codex ApiKey schema `{"OPENAI_API_KEY": ...}`，
    /// 避免任何漏改的调用点把 Relay 当 ChatGPT OAuth 写出去（缺 id_token 导致登录失败）。
    /// 见 codex 源码 codex-rs/login/src/auth/storage.rs::AuthDotJson 的 schema 定义。
    fn normalize_codex_auth_for_disk(auth: &serde_json::Value) -> serde_json::Value {
        let is_relay_legacy = auth
            .pointer("/tokens/account_id")
            .and_then(|v| v.as_str())
            .map(|s| s.starts_with("relay:"))
            .unwrap_or(false);
        if is_relay_legacy {
            let api_key = auth
                .pointer("/tokens/access_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return serde_json::json!({ "OPENAI_API_KEY": api_key });
        }
        auth.clone()
    }

    pub fn write_codex_auth(auth: &serde_json::Value) -> Result<(), String> {
        let path = Self::codex_auth_path();
        println!("写入 auth.json 到路径: {:?}", path);

        // 确保目录存在
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {}", e))?;
            ensure_private_dir_permissions(parent)?;
        }

        let mut auth = Self::normalize_codex_auth_for_disk(auth);
        if SERVER_OWNS_REFRESH.load(std::sync::atomic::Ordering::Relaxed) {
            withhold_disk_refresh_token(&mut auth);
        }
        let content =
            serde_json::to_string_pretty(&auth).map_err(|e| format!("序列化失败: {}", e))?;

        // 原子写入：先写临时文件，再重命名
        let tmp_path = path.with_extension("tmp");
        write_text_secure(&tmp_path, &content).map_err(|e| format!("写入临时文件失败: {}", e))?;

        fs::rename(&tmp_path, &path)
            .map_err(|e| format!("重命名文件失败 (Atomic Write): {}", e))?;
        ensure_private_file_permissions(&path)?;

        Ok(())
    }

    /// 重新授权：把新拿到的 OAuth 令牌写回已有账号，保留 id、节点、备注、切号与生图设置。
    ///
    /// 邮箱必须与 `target_id` 一致，否则拒绝保存（防止在隔离 Chrome 里登错号覆盖别人）。
    /// 同邮箱优先写回目标账号；目标与新令牌不是同一工作区时，写回同邮箱下身份一致的账号。
    /// 返回 `Ok(None)` 表示同邮箱下没有这个工作区的账号，由调用方按新账号添加。
    pub fn reauthorize_oauth_account(
        &mut self,
        target_id: &str,
        email: &str,
        auth_json: &Value,
    ) -> Result<Option<String>, String> {
        let target = self
            .accounts
            .get(target_id)
            .ok_or_else(|| "要重新授权的账号已不存在，请刷新列表后重试".to_string())?;
        let email_key = email.trim().to_ascii_lowercase();
        if target.name.trim().to_ascii_lowercase() != email_key {
            return Err(format!(
                "刚才登录的是 {}，不是要重新授权的 {}，未保存。请在授权窗口里登录正确的账号。",
                email.trim(),
                target.name.trim()
            ));
        }
        let target_identity_unknown = Self::extract_openai_user_id(&target.auth_json).is_none()
            && Self::extract_account_id(&target.auth_json).is_none();
        let chosen = if target_identity_unknown
            || Self::auth_identity_matches(&target.auth_json, auth_json)
        {
            Some(target_id.to_string())
        } else {
            self.accounts
                .values()
                .find(|a| {
                    a.is_chatgpt_oauth()
                        && a.name.trim().to_ascii_lowercase() == email_key
                        && Self::auth_identity_matches(&a.auth_json, auth_json)
                })
                .map(|a| a.id.clone())
        };
        let Some(id) = chosen else {
            return Ok(None);
        };
        let account = self
            .accounts
            .get_mut(&id)
            .ok_or_else(|| "要重新授权的账号已不存在".to_string())?;
        match (account.auth_json.as_object_mut(), auth_json.as_object()) {
            (Some(existing), Some(fresh)) => {
                for (key, value) in fresh {
                    existing.insert(key.clone(), value.clone());
                }
            }
            _ => account.auth_json = auth_json.clone(),
        }
        account.refresh_token = Self::extract_refresh_token(auth_json);
        account.is_logged_out = false;
        account.is_token_invalid = false;
        account.keepalive.last_error = None;
        Ok(Some(id))
    }

    /// 添加新账号
    pub fn add_account(
        &mut self,
        name: String,
        auth_json: serde_json::Value,
        notes: Option<String>,
    ) -> Account {
        let id = uuid::Uuid::new_v4().to_string();
        let refresh_token = Self::extract_refresh_token(&auth_json);
        let initial_proxy_node = {
            let email_key = crate::proxy_nodes::normalize_email_key(&name);
            let inherited = email_key.as_deref().and_then(|key| {
                self.accounts.values().find_map(|a| {
                    (a.is_chatgpt_oauth()
                        && crate::proxy_nodes::normalize_email_key(&a.name).as_deref() == Some(key))
                    .then(|| a.proxy_node.clone())
                    .flatten()
                })
            });
            inherited.or_else(|| crate::proxy_nodes::cpm_node_for_email(&name))
        };
        let account = Account {
            id: id.clone(),
            name,
            auth_json,
            refresh_token, // 从 auth_json 尝试提取
            created_at: Utc::now(),
            last_used: None,
            notes,
            account_expires_at: None,
            window_priming: WindowPrimingState::default(),
            cached_quota: None,
            keepalive: KeepaliveState::default(),
            is_banned: false,
            is_token_invalid: false,
            is_logged_out: false,
            kind: AccountKind::Legacy,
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
            text_auto_switch_enabled: false,
            image_auto_switch_enabled: false,
            routing_prefs_revision: 0,
            workspace_name: None,
            workspace_role: None,
            empty_response_streak: 0,
            last_empty_response_at: None,
            routing_override: None,
            proxy_node: initial_proxy_node,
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

        self.accounts.insert(id.clone(), account.clone());

        // 如果是第一个账号，设为当前
        if self.current.is_none() {
            self.current = Some(id);
        }

        account
    }

    /// 添加中转站账号（Relay 类型）。
    ///
    /// 不同于 OAuth/官方 API key：sk- 永久有效、不可 refresh、上游打 base_url。
    #[allow(clippy::too_many_arguments)]
    pub fn add_relay_account(
        &mut self,
        name: String,
        base_url: String,
        api_key: String,
        homepage: Option<String>,
        usage_preset: Option<String>,
        usage_cookie: Option<String>,
        notes: Option<String>,
        model_map: Option<std::collections::HashMap<String, String>>,
        model_fallback: Option<String>,
        relay_protocol: Option<String>,
        relay_category: Option<String>,
    ) -> Account {
        let id = uuid::Uuid::new_v4().to_string();
        let normalized_base = base_url.trim().trim_end_matches('/').to_string();
        let auth_json = serde_json::json!({
            "tokens": {
                "access_token": api_key,
                // account_id 仅做内部唯一性占位，UI 显示用 name
                "account_id": format!("relay:{}", id),
            },
            "last_refresh": Utc::now().to_rfc3339(),
        });

        let account = Account {
            id: id.clone(),
            name,
            auth_json,
            refresh_token: None,
            created_at: Utc::now(),
            last_used: None,
            notes,
            account_expires_at: None,
            window_priming: WindowPrimingState::default(),
            cached_quota: None,
            keepalive: KeepaliveState::default(),
            is_banned: false,
            is_token_invalid: false,
            is_logged_out: false,
            kind: AccountKind::Relay,
            relay_base_url: Some(normalized_base),
            relay_homepage: homepage,
            relay_usage_preset: usage_preset,
            relay_usage_cookie: usage_cookie,
            relay_usage_cache: None,
            relay_model_map: model_map,
            relay_model_catalog: Vec::new(),
            relay_model_fallback: model_fallback,
            relay_protocol,
            relay_category,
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

        self.accounts.insert(id.clone(), account.clone());
        crate::relay_catalog::ensure_currents(self);
        // Native model-routed relays never replace the Codex current identity.
        if self.current.is_none() && account.relay_protocol_or_default() != "responses" {
            self.current = Some(id);
        }
        account
    }

    /// 添加 Google Antigravity OAuth 账号。
    ///
    /// OAuth token、邮箱和 project_id 保存在 provider 自己的 auth_json 中，
    /// 不参与 Codex `auth.json` 的当前账号切换。
    pub fn add_antigravity_account(
        &mut self,
        name: String,
        auth_json: serde_json::Value,
        notes: Option<String>,
    ) -> Account {
        let id = uuid::Uuid::new_v4().to_string();
        let refresh_token = Self::extract_refresh_token(&auth_json);
        let account = Account {
            id: id.clone(),
            name,
            auth_json,
            refresh_token,
            created_at: Utc::now(),
            last_used: None,
            notes,
            account_expires_at: None,
            window_priming: WindowPrimingState::default(),
            cached_quota: None,
            keepalive: KeepaliveState::default(),
            is_banned: false,
            is_token_invalid: false,
            is_logged_out: false,
            kind: AccountKind::AntigravityOauth,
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

        self.accounts.insert(id, account.clone());
        if self.settings.current_antigravity_account_id.is_none() {
            self.settings.current_antigravity_account_id = Some(account.id.clone());
        }
        account
    }

    /// 按账号设置出口代理节点，并自动联动同一邮箱下的所有 ChatGPT 账号（同邮箱共用一个 IP）。
    /// `node = None` 或空字符串表示清除绑定、恢复默认（Clash Verge ChatGPT 节点）。
    pub fn set_proxy_node_for_account(
        &mut self,
        id: &str,
        node: Option<String>,
    ) -> Result<Vec<String>, String> {
        let normalized_node = node
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let email_key = {
            let acc = self
                .accounts
                .get(id)
                .ok_or_else(|| format!("Account not found: {id}"))?;
            if !acc.is_chatgpt_oauth() {
                return Err("出口代理节点仅支持 ChatGPT 账号".to_string());
            }
            crate::proxy_nodes::normalize_email_key(&acc.name)
        };
        let mut updated_ids = Vec::new();
        for (aid, acc) in self.accounts.iter_mut() {
            if !acc.is_chatgpt_oauth() {
                continue;
            }
            let same_target = aid == id
                || email_key
                    .as_deref()
                    .is_some_and(|key| crate::proxy_nodes::normalize_email_key(&acc.name).as_deref() == Some(key));
            if same_target {
                acc.proxy_node = normalized_node.clone();
                acc.proxy_error_streak = 0;
                acc.last_proxy_error_at = None;
                acc.last_proxy_error = None;
                updated_ids.push(aid.clone());
            }
        }
        crate::proxy_nodes::sync_account_bindings(&self.accounts);
        Ok(updated_ids)
    }

    /// 用 Chrome Profile Manager 的 `profiles.json` 对齐所有 ChatGPT 账号的出口代理节点。
    /// 不在 CPM 里的邮箱保持原样（`None` 即默认走 Clash Verge ChatGPT 节点）。
    /// 返回 `(已更新账号数, 命中 CPM 的账号列表 (id, node))`。
    pub fn sync_proxy_nodes_from_cpm(
        &mut self,
        overwrite_existing: bool,
    ) -> (usize, Vec<(String, String)>) {
        let cpm_map = crate::proxy_nodes::load_cpm_email_proxy_map();
        if cpm_map.is_empty() {
            return (0, Vec::new());
        }
        let mut updated = 0usize;
        let mut applied = Vec::new();
        for (aid, acc) in self.accounts.iter_mut() {
            if !acc.is_chatgpt_oauth() {
                continue;
            }
            let Some(email_key) = crate::proxy_nodes::normalize_email_key(&acc.name) else {
                continue;
            };
            let Some(cpm_node) = cpm_map.get(&email_key) else {
                continue;
            };
            if overwrite_existing || acc.proxy_node.is_none() {
                if acc.proxy_node.as_deref() != Some(cpm_node.as_str()) {
                    acc.proxy_node = Some(cpm_node.clone());
                    updated += 1;
                }
                applied.push((aid.clone(), cpm_node.clone()));
            }
        }
        (updated, applied)
    }

    /// 切换到指定账号
    /// 切号：改 store.current + 写 ~/.codex/auth.json。
    ///
    /// 历史上 `hot` 参数控制"是否跳过写 auth.json"——目的是代理在跑时省一次 IO。
    /// 但实测发现：hot 模式下虽然 proxy 注入新号 token 让 codex 拿到 200，但
    /// **disk auth.json 没同步会让 codex 端的某些状态（IDE 显示、UnauthorizedRecovery
    /// 触发时的校验、以及"账号同步状态"UI 提示）感到不一致**，用户要手动"继续"
    /// codex 才肯往下跑——这违背了 hot 的初衷。
    ///
    /// 现在 always 写 disk：写盘几毫秒 IO 几乎免费，但能保证 store ↔ disk 永远一致。
    /// `hot` 参数保留但不再影响行为，避免改太多调用点。
    ///
    /// **手机锚例外（v0.7+）**：当集群存在 anchor 且目标 != anchor 时，
    /// disk 永远保持 anchor 的 auth.json 不动 —— 这样 Codex.app 看到的
    /// `chatgpt_account_id` 永远是 anchor 那个号，手机 ↔ Mac 的 WS bridge
    /// 不掉线；proxy 出口侧仍然按 `store.current` 路由到目标号。
    pub fn switch_to(&mut self, id: &str, _hot_legacy: bool) -> Result<(), String> {
        let anchor_id = self.session_anchor_id();
        let target_is_anchor = anchor_id.as_deref() == Some(id);

        let account = self
            .accounts
            .get_mut(id)
            .ok_or_else(|| format!("账号不存在: {}", id))?;

        account.last_used = Some(Utc::now());

        println!("正在切换账号: {}", id);
        if anchor_id.is_some() && !target_is_anchor {
            // anchor 模式 + 切到非 anchor：跳过写 auth.json，让 Codex.app 仍以 anchor 身份在线。
            println!(
                "[Switch] 手机锚生效（anchor={}），目标 {} 非 anchor → 跳过写 auth.json",
                anchor_id.as_deref().unwrap_or("?"),
                id,
            );
        } else {
            // 无 anchor 或切回 anchor 自身：照旧落盘。
            // Relay 走 ApiKey schema，订阅号走原 OAuth schema —— 见 to_codex_auth_value 注释。
            Self::write_codex_auth(&account.to_codex_auth_value())?;
            println!("账号切换成功: auth.json 已更新");
        }

        self.current = Some(id.to_string());
        Ok(())
    }

    /// 删除账号
    pub fn delete_account(&mut self, id: &str) -> Result<(), String> {
        if !self.accounts.contains_key(id) {
            return Err(format!("账号不存在: {}", id));
        }

        self.accounts.remove(id);
        crate::relay_catalog::ensure_currents(self);

        // 如果删除的是当前账号，清空 current
        if self.current.as_deref() == Some(id) {
            self.current = self.accounts.keys().next().cloned();
        }
        if self.settings.current_antigravity_account_id.as_deref() == Some(id) {
            self.settings.current_antigravity_account_id = None;
            self.ensure_current_antigravity_account();
        }

        Ok(())
    }

    /// 获取当前手机锚账号 ID（最多一个）
    pub fn session_anchor_id(&self) -> Option<String> {
        self.accounts
            .values()
            .find(|a| a.is_session_anchor)
            .map(|a| a.id.clone())
    }

    /// 获取当前手机锚账号引用
    pub fn session_anchor(&self) -> Option<&Account> {
        self.accounts.values().find(|a| a.is_session_anchor)
    }

    /// 把指定账号设为手机锚（同时清空其他账号的 anchor 标记）；
    /// `enabled = false` 时只是取消该账号的 anchor，整体回退到"无 anchor"状态。
    /// 不在此处写 auth.json —— 调用方决定是否触发盘面同步。
    ///
    /// **只允许 ChatGPT 订阅号当 anchor**：Codex.app `/codex/remote/control/*`
    /// 强制要求请求里带 `chatgpt_account_id` claim，Relay / OpenAI API key 没有
    /// 这个 claim，硬设了只会让 Codex.app 拿 anchor 的"假" auth.json 时把请求
    /// 头里的 chatgpt_account_id 塞空，手机 bridge enroll 立刻失败。
    pub fn set_session_anchor(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let account = self
            .accounts
            .get(id)
            .ok_or_else(|| format!("账号不存在: {}", id))?;
        if enabled && !account.is_chatgpt_oauth() {
            return Err(
                "手机锚只能设在 ChatGPT 订阅号上（Relay / OpenAI API key 不带 chatgpt_account_id，Codex.app 手机 bridge 无法鉴权）"
                    .to_string(),
            );
        }
        if enabled {
            // 互斥：先清其他，再开当前
            for acc in self.accounts.values_mut() {
                if acc.id != id {
                    acc.is_session_anchor = false;
                }
            }
            if let Some(acc) = self.accounts.get_mut(id) {
                acc.is_session_anchor = true;
            }
        } else if let Some(acc) = self.accounts.get_mut(id) {
            acc.is_session_anchor = false;
        }
        Ok(())
    }

    /// 给定账号是否被允许覆盖磁盘 `~/.codex/auth.json`。
    /// - 无 anchor → 任何账号都可以写盘（旧行为）
    /// - 有 anchor 且 id == anchor → true
    /// - 有 anchor 且 id != anchor → false（跳过写盘，保留 anchor 的磁盘镜像）
    pub fn should_write_disk_for(&self, account_id: &str) -> bool {
        match self.session_anchor_id() {
            None => true,
            Some(anchor_id) => anchor_id == account_id,
        }
    }

    /// 退出兜底：确保 anchor 的 auth.json 落盘且 `expires_at` 是真实 JWT exp。
    ///
    /// **当前状态（已与 codex 源码对齐）**：`write_codex_auth_extended_expiry` 在
    /// 平时就一直写真实 JWT exp（不再撒谎 +24h），原因：实测 codex-rs/login/src/
    /// token_data.rs::parse_jwt_expiration → codex CLI 只解 JWT exp claim 决定
    /// 是否 refresh，根本不读 auth.json 的 `expires_at`。撒谎对 codex 无效。
    ///
    /// 因此这个"退出兜底"现在主要是**幂等保险**：磁盘大概率已经是真实 exp（从
    /// 上次正常 rotate 时写的），但 anchor 切过号/被改过的边缘情况下，退出时
    /// 再写一遍能保证 disk 跟 store 完全一致。
    ///
    /// **历史背景**（v0.7.1）：早期 `write_codex_auth_extended_expiry` 撒谎
    /// expires_at=+24h，依赖此函数在退出时改回真值。现 v0.7.3+ 平时就写真值，
    /// 此函数从"修补撒谎"退化为"幂等再写一次"。
    pub fn restore_disk_real_expiry_for_anchor(&self) -> Result<bool, String> {
        let Some(anchor) = self.session_anchor() else {
            return Ok(false);
        };
        let mut auth = anchor.to_codex_auth_value();
        if let Some(real_exp_iso) = extract_access_token_jwt_exp_iso(&auth) {
            if let Some(tokens) = auth.get_mut("tokens").and_then(|v| v.as_object_mut()) {
                tokens.insert(
                    "expires_at".to_string(),
                    serde_json::Value::String(real_exp_iso),
                );
            }
        }
        Self::write_codex_auth(&auth)?;
        Ok(true)
    }

    /// 更新账号信息
    pub fn update_account(
        &mut self,
        id: &str,
        name: Option<String>,
        notes: Option<String>,
        account_expires_at: Option<String>,
    ) -> Result<(), String> {
        // 先校验再修改账号，避免日期无效时 name/notes 已经被部分写入。
        let normalized_expiry = match account_expires_at {
            Some(raw) => {
                let value = raw.trim();
                if value.is_empty() {
                    Some(None)
                } else {
                    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                        .map_err(|_| "账号到期日格式必须是 YYYY-MM-DD".to_string())?;
                    Some(Some(value.to_string()))
                }
            }
            None => None,
        };

        let account = self
            .accounts
            .get_mut(id)
            .ok_or_else(|| format!("账号不存在: {}", id))?;

        if let Some(n) = name {
            account.name = n;
        }
        if notes.is_some() {
            account.notes = notes;
        }
        if let Some(value) = normalized_expiry {
            account.account_expires_at = value;
        }

        Ok(())
    }

    /// 更新 Relay usage 专用 Cookie，并清掉旧 usage cache，避免 UI 显示旧配额。
    pub fn update_relay_usage_cookie(
        &mut self,
        id: &str,
        usage_cookie: Option<String>,
    ) -> Result<(), String> {
        let account = self
            .accounts
            .get_mut(id)
            .ok_or_else(|| format!("账号不存在: {}", id))?;
        if !account.is_relay() {
            return Err("不是中转站账号".to_string());
        }
        account.relay_usage_cookie = usage_cookie;
        account.relay_usage_cache = None;
        Ok(())
    }

    /// 设置某账号是否允许“非活跃保活刷新”
    pub fn set_inactive_refresh_enabled(&mut self, id: &str, enabled: bool) -> Result<(), String> {
        let account = self
            .accounts
            .get_mut(id)
            .ok_or_else(|| format!("账号不存在: {}", id))?;
        account.keepalive.inactive_refresh_enabled = enabled;
        Ok(())
    }

    /// 获取所有账号列表
    pub fn list_accounts(&self) -> Vec<&Account> {
        let mut accounts: Vec<_> = self.accounts.values().collect();
        accounts.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        accounts
    }

    /// 导出配置
    pub fn export(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("导出失败: {}", e))
    }

    /// 导入配置
    pub fn import(json: &str) -> Result<Self, String> {
        let mut store: Self = serde_json::from_str(json).map_err(|e| format!("导入失败: {}", e))?;
        store.backfill_refresh_tokens();
        Ok(store)
    }
    /// 从 auth_json 中提取 refresh_token（兼容 tokens.refresh_token 或根级 refresh_token）
    pub fn extract_refresh_token(auth_json: &Value) -> Option<String> {
        auth_json
            .get("tokens")
            .and_then(|t| t.get("refresh_token"))
            .or_else(|| auth_json.get("refresh_token"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }

    /// 从 auth_json 中提取 access_token
    pub fn extract_access_token(auth_json: &Value) -> Option<String> {
        // 优先从 tokens 对象取
        let from_tokens = auth_json.get("tokens").and_then(|t| {
            // tokens 可能是对象或字符串（历史数据兼容）
            if t.is_object() {
                t.get("access_token").and_then(|v| v.as_str())
            } else if let Some(s) = t.as_str() {
                // tokens 被存为 Python repr 字符串，尝试提取
                extract_token_from_str(s, "access_token")
            } else {
                None
            }
        });

        from_tokens
            .or_else(|| auth_json.get("access_token").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }
}

/// 从 `tokens.access_token` (JWT) 解出 `exp` claim 并转 RFC3339。
/// 用于 v0.7.1 退出兜底：OpenAI 给的 access_token JWT 真实寿命 ~240h，
/// 远大于 OAuth response 里 `expires_in: 86400` 字段，所以单独走 JWT 解码。
/// access_token JWT 距过期还剩多少秒（负数 = 已过期；None = 无 token / 解不出 exp）。
/// 手机锚保活用：client 拉到锚 token 后据此判断要不要让 Server 强刷。
pub fn access_token_ttl_secs(auth: &Value) -> Option<i64> {
    let iso = extract_access_token_jwt_exp_iso(auth)?;
    let exp = chrono::DateTime::parse_from_rfc3339(&iso).ok()?.timestamp();
    Some(exp - Utc::now().timestamp())
}

fn extract_access_token_jwt_exp_iso(auth: &Value) -> Option<String> {
    use base64::Engine;
    let at = auth
        .get("tokens")
        .and_then(|t| t.get("access_token"))
        .and_then(|v| v.as_str())?;
    let parts: Vec<&str> = at.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    let exp = claims.get("exp")?.as_i64()?;
    chrono::DateTime::<chrono::Utc>::from_timestamp(exp, 0).map(|dt| dt.to_rfc3339())
}

/// 从 Python repr 格式的字符串中提取 token 值
/// 如: "{'access_token': 'eyJ...', 'refresh_token': '...'}"
fn extract_token_from_str<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("'{}': '", key);
    if let Some(start) = s.find(&pattern) {
        let value_start = start + pattern.len();
        if let Some(end) = s[value_start..].find('\'') {
            return Some(&s[value_start..value_start + end]);
        }
    }
    None
}

impl AccountStore {
    /// 从 auth_json 中提取 account_id
    pub fn extract_account_id(auth_json: &Value) -> Option<String> {
        auth_json
            .get("tokens")
            .and_then(|t| t.get("account_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }

    /// 同 uid（同一 OpenAI 用户）有多条账号时，判断 `account_id` 是否是"次要副本"。
    /// 同一 user 的多个 grant（如个人 free 空间 + team 空间）共用一条 refresh-token 轮换家族——
    /// 若多条都跑后台刷新会互相把对方 rt 轮废（reused → invalidated）。所以后台保活/额度刷新
    /// 只动"主号"，次要副本返回 true、跳过不碰 rt。
    /// 主号挑选优先级：当前号 → last_used 最新 → created_at 最新 → id 字典序。
    pub fn is_secondary_uid_duplicate(&self, account_id: &str) -> bool {
        let uid = match self
            .accounts
            .get(account_id)
            .and_then(|a| Self::extract_openai_user_id(&a.auth_json))
        {
            Some(u) if !u.is_empty() => u,
            _ => return false,
        };
        let group: Vec<&Account> = self
            .accounts
            .values()
            .filter(|a| Self::extract_openai_user_id(&a.auth_json).as_deref() == Some(uid.as_str()))
            .collect();
        if group.len() <= 1 {
            return false;
        }
        let primary = group.iter().max_by(|a, b| {
            let ca = self.current.as_deref() == Some(a.id.as_str());
            let cb = self.current.as_deref() == Some(b.id.as_str());
            ca.cmp(&cb)
                .then_with(|| a.last_used.cmp(&b.last_used))
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        match primary {
            Some(p) => p.id.as_str() != account_id,
            None => false,
        }
    }

    /// 账号身份是否一致（seat 级）。
    ///
    /// **user_id 优先**：team 多成员共用同一 `chatgpt_account_id`(workspace)，只比
    /// account_id 会把不同成员判成同号 → sync 时把兄弟 seat 的 rt 串过来 → 两边 rt 一起被
    /// OpenAI 标 refresh_token_reused 而死号。所以两侧都有 user_id 时必须 user_id 一致；
    /// 缺 user_id 才退回 account_id 比较（老逻辑兜底）。
    pub fn auth_identity_matches(local_auth: &Value, external_auth: &Value) -> bool {
        let local_uid = Self::extract_openai_user_id(local_auth);
        let external_uid = Self::extract_openai_user_id(external_auth);
        if let (Some(local), Some(external)) = (local_uid.as_deref(), external_uid.as_deref()) {
            if local != external {
                return false;
            }
            // user_id 一致；若两侧都带 account_id，再要求 workspace 也一致（防跨 workspace 误配）
            let local_account_id = Self::extract_account_id(local_auth);
            let external_account_id = Self::extract_account_id(external_auth);
            if let (Some(la), Some(ea)) =
                (local_account_id.as_deref(), external_account_id.as_deref())
            {
                return la == ea;
            }
            return true;
        }

        // 缺 user_id：退回 account_id 比较
        let local_account_id = Self::extract_account_id(local_auth);
        let external_account_id = Self::extract_account_id(external_auth);
        if let (Some(local), Some(external)) =
            (local_account_id.as_deref(), external_account_id.as_deref())
        {
            return local == external;
        }
        false
    }

    fn extract_jwt_claims_from_auth(auth_json: &Value, token_key: &str) -> Option<Value> {
        let token = auth_json
            .get("tokens")
            .and_then(|t| t.get(token_key))
            .or_else(|| auth_json.get(token_key))
            .and_then(|v| v.as_str())?;

        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return None;
        }

        use base64::Engine;
        let payload_part = parts[1];
        let mut padded = payload_part.to_string();
        while !padded.len().is_multiple_of(4) {
            padded.push('=');
        }

        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload_part)
            .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&padded))
            .ok()?;
        let json_str = String::from_utf8(decoded).ok()?;
        serde_json::from_str(&json_str).ok()
    }

    /// 从原始 Token 字符串提取 JWT Claims
    pub fn extract_jwt_claims_from_token(token: &str) -> Result<Value, String> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err("无效的 Token 格式".to_string());
        }

        use base64::Engine;
        let payload_part = parts[1];
        let mut padded = payload_part.to_string();
        while !padded.len().is_multiple_of(4) {
            padded.push('=');
        }

        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload_part)
            .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&padded))
            .map_err(|e| format!("Base64 解码失败: {}", e))?;
        let json_str = String::from_utf8(decoded).map_err(|e| format!("UTF-8 转换失败: {}", e))?;
        serde_json::from_str(&json_str).map_err(|e| format!("JSON 解析失败: {}", e))
    }

    /// 从 auth_json 中提取邮箱（优先 id_token claims）
    pub fn extract_email(auth_json: &Value) -> Option<String> {
        let claims = Self::extract_jwt_claims_from_auth(auth_json, "id_token")
            .or_else(|| Self::extract_jwt_claims_from_auth(auth_json, "access_token"))?;

        claims
            .get("email")
            .and_then(|v| v.as_str())
            .or_else(|| {
                claims
                    .get("https://api.openai.com/profile")
                    .and_then(|v| v.get("email"))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    }

    /// 从 auth_json 中提取 last_refresh（RFC3339 或时间戳）
    pub fn extract_last_refresh(auth_json: &Value) -> Option<DateTime<Utc>> {
        let raw = auth_json.get("last_refresh")?;
        if let Some(s) = raw.as_str() {
            return chrono::DateTime::parse_from_rfc3339(s)
                .map(|dt| dt.with_timezone(&Utc))
                .ok();
        }
        if let Some(ts) = raw.as_i64() {
            let secs = if ts > 1_000_000_000_000 {
                ts / 1000
            } else {
                ts
            };
            return chrono::DateTime::<Utc>::from_timestamp(secs, 0);
        }
        None
    }

    /// 是否需要按间隔触发本地刷新（已停用，统一交由 Codex 按需维护）
    pub fn needs_refresh_by_interval(_auth_json: &Value) -> bool {
        false
    }

    /// 为缺失 refresh_token 的账号做一次回填
    fn backfill_refresh_tokens(&mut self) -> bool {
        let mut changed = false;
        for account in self.accounts.values_mut() {
            if account
                .refresh_token
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(false)
            {
                account.refresh_token = None;
                changed = true;
            }
            if account.refresh_token.is_none() {
                if let Some(rt) = Self::extract_refresh_token(&account.auth_json) {
                    account.refresh_token = Some(rt);
                    changed = true;
                }
            }
        }
        changed
    }

    /// 列出缺失 refresh_token 的账号（用于导入校验）
    pub fn accounts_missing_refresh_token(&self) -> Vec<String> {
        self.accounts
            .values()
            .filter(|account| account.refresh_token.is_none())
            .map(|account| account.name.clone())
            .collect()
    }

    pub fn accounts_missing_last_refresh(&self) -> Vec<String> {
        self.accounts
            .values()
            .filter(|account| Self::extract_last_refresh(&account.auth_json).is_none())
            .map(|account| account.name.clone())
            .collect()
    }

    /// 记录保活刷新尝试结果（失败）
    pub fn mark_keepalive_attempt_failed(&mut self, id: &str, reason: String) {
        if let Some(account) = self.accounts.get_mut(id) {
            account.keepalive.last_attempt_at = Some(Utc::now());
            account.keepalive.last_error = Some(reason);
        }
    }

    /// 记录保活刷新成功
    ///
    /// 同时清掉 `is_token_invalid` / `is_logged_out` —— refresh_token 都能拿到新
    /// access_token，说明 token 没真过期，之前那次 TOKEN_INVALID 是 transient。
    /// 不清这俩 flag 的话，UI 会一直挂着"过期"badge（last_error 是 null，badge 是 sticky）。
    pub fn mark_keepalive_attempt_success(&mut self, id: &str) {
        if let Some(account) = self.accounts.get_mut(id) {
            let now = Utc::now();
            account.keepalive.last_attempt_at = Some(now);
            account.keepalive.last_success_at = Some(now);
            account.keepalive.last_error = None;
            account.is_token_invalid = false;
            account.is_logged_out = false;
        }
    }

    /// 对非当前账号：是否应触发保活刷新
    pub fn should_refresh_inactive_account(account: &Account, inactive_refresh_days: u32) -> bool {
        if !account.is_openai_account() {
            return false;
        }
        if !account.keepalive.inactive_refresh_enabled {
            return false;
        }
        let refresh_days = i64::from(inactive_refresh_days.max(1));
        match Self::extract_last_refresh(&account.auth_json) {
            Some(last) => last <= Utc::now() - chrono::Duration::days(refresh_days),
            None => true,
        }
    }

    /// 应用 refresh token 成功返回的新令牌（原子更新账号结构）
    pub fn apply_refreshed_tokens(
        account: &mut Account,
        access_token: String,
        refresh_token: Option<String>,
        id_token: Option<String>,
        expires_in: Option<u64>,
    ) {
        let now = Utc::now();

        if let Some(obj) = account.auth_json.as_object_mut() {
            // 如果 tokens 不存在或不是对象（如被存为字符串），重建为空对象
            let needs_reset = obj.get("tokens").map(|v| !v.is_object()).unwrap_or(true);
            if needs_reset {
                obj.insert("tokens".to_string(), serde_json::json!({}));
            }
            if let Some(tokens_obj) = obj.get_mut("tokens").and_then(|v| v.as_object_mut()) {
                tokens_obj.insert("access_token".to_string(), serde_json::json!(access_token));

                if let Some(rt) = refresh_token.as_ref() {
                    tokens_obj.insert("refresh_token".to_string(), serde_json::json!(rt));
                } else if let Some(existing_rt) = account.refresh_token.as_deref() {
                    if tokens_obj.get("refresh_token").is_none() {
                        tokens_obj
                            .insert("refresh_token".to_string(), serde_json::json!(existing_rt));
                    }
                }

                if let Some(idt) = id_token {
                    tokens_obj.insert("id_token".to_string(), serde_json::json!(idt));
                }

                if let Some(expires_secs) = expires_in {
                    let expires_at =
                        (now + chrono::Duration::seconds(expires_secs as i64)).to_rfc3339();
                    tokens_obj.insert("expires_at".to_string(), serde_json::json!(expires_at));
                }
            }
            obj.insert(
                "last_refresh".to_string(),
                serde_json::json!(now.to_rfc3339()),
            );
        }

        if let Some(rt) = refresh_token {
            account.refresh_token = Some(rt);
        } else if account.refresh_token.is_none() {
            account.refresh_token = Self::extract_refresh_token(&account.auth_json);
        }
    }

    /// 使用提供的 auth.json 同步指定账号
    /// 返回是否发生了更新
    pub fn sync_account_from_auth_json(&mut self, id: &str, auth_json: Value) -> bool {
        if let Some(account) = self.accounts.get_mut(id) {
            return Self::sync_account_from_auth_json_inner(account, auth_json);
        }
        false
    }

    fn sync_account_from_auth_json_inner(account: &mut Account, auth_json: Value) -> bool {
        // 安全检查：必须满足“身份一致（account_id/uid）”
        let local_account_id = Self::extract_account_id(&account.auth_json);
        let external_account_id = Self::extract_account_id(&auth_json);
        let local_uid = Self::extract_openai_user_id(&account.auth_json);
        let external_uid = Self::extract_openai_user_id(&auth_json);

        if !Self::auth_identity_matches(&account.auth_json, &auth_json) {
            eprintln!(
                "拒绝同步：身份不匹配 (外部 account_id: {:?}, 本地 account_id: {:?}, 外部 uid: {:?}, 本地 uid: {:?})",
                external_account_id, local_account_id, external_uid, local_uid
            );
            return false;
        }

        let local_name = account.name.trim().to_lowercase();
        let external_email = Self::extract_email(&auth_json).map(|s| s.to_lowercase());
        if local_name.contains('@') {
            if let Some(email) = external_email {
                if email != local_name {
                    eprintln!(
                        "拒绝同步：账号名与 token 邮箱不一致 (name: {:?}, token email: {:?})",
                        account.name, email
                    );
                    return false;
                }
            }
        }

        Self::sync_account_auth(account, auth_json);
        true
    }

    fn sync_account_auth(account: &mut Account, mut auth_json: Value) {
        if auth_json.get("last_refresh").is_none() {
            if let Some(existing) = account.auth_json.get("last_refresh") {
                if let Some(obj) = auth_json.as_object_mut() {
                    obj.insert("last_refresh".to_string(), existing.clone());
                }
            }
        }

        let new_rt = Self::extract_refresh_token(&auth_json);
        let fallback_rt = new_rt
            .clone()
            .or_else(|| account.refresh_token.clone())
            .or_else(|| Self::extract_refresh_token(&account.auth_json));

        if let Some(rt) = fallback_rt.as_deref() {
            if let Some(obj) = auth_json.as_object_mut() {
                if let Some(tokens_obj) = obj.get_mut("tokens").and_then(|v| v.as_object_mut()) {
                    // "" is what we write to disk in client mode; it must not wipe the store's.
                    let missing = tokens_obj
                        .get("refresh_token")
                        .and_then(|v| v.as_str())
                        .map_or(true, |v| v.trim().is_empty());
                    if missing {
                        tokens_obj.insert("refresh_token".to_string(), serde_json::json!(rt));
                    }
                }
            }
        }

        if let Some(rt) = new_rt {
            account.refresh_token = Some(rt);
        }

        account.auth_json = auth_json;
    }

    pub fn extract_openai_user_id(auth_json: &Value) -> Option<String> {
        let claims = Self::extract_jwt_claims_from_auth(auth_json, "access_token")?;

        // 1. 尝试特定的 profile 嵌套路径 (从 cat 输出看有这种结构)
        if let Some(profile) = claims.get("https://api.openai.com/profile") {
            if let Some(uid) = profile.get("user_id").and_then(|v| v.as_str()) {
                return Some(uid.to_string());
            }
        }

        // 2. 尝试常见 claim
        claims
            .get("https://api.openai.com/auth/user_id")
            .and_then(|v| v.as_str())
            .or_else(|| claims.get("user_id").and_then(|v| v.as_str()))
            .or_else(|| claims.get("sub").and_then(|v| v.as_str()))
            .map(|s| s.to_string())
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn google_credentials_never_enter_openai_keepalive() {
        let mut store = super::AccountStore::default();
        let mut google = store.add_antigravity_account(
            "google".into(),
            serde_json::json!({
                "tokens":{"refresh_token":"test-google-rt"}
            }),
            None,
        );
        google.keepalive.inactive_refresh_enabled = true;
        assert!(!super::AccountStore::should_refresh_inactive_account(
            &google, 1
        ));
        let mut openai = google.clone();
        openai.kind = super::AccountKind::ChatgptOauth;
        assert!(super::AccountStore::should_refresh_inactive_account(
            &openai, 1
        ));
        let shared = std::sync::Arc::new(std::sync::Mutex::new(store));
        let error = crate::oauth::refresh_access_token_locked_fresh(&shared, &google.id)
            .await
            .unwrap_err();
        assert!(error.contains("Non-OpenAI account"));
    }

    use super::*;
    use base64::Engine;

    fn make_id_token(email: &str, account_id: &str) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
            r#"{{"email":"{}","https://api.openai.com/auth":{{"chatgpt_account_id":"{}"}}}}"#,
            email, account_id
        ));
        format!("{header}.{payload}.sig")
    }

    fn auth_with_identity(email: &str, account_id: &str, refresh_token: &str) -> Value {
        serde_json::json!({
            "tokens": {
                "account_id": account_id,
                "refresh_token": refresh_token,
                "id_token": make_id_token(email, account_id),
                "access_token": "at.test.token"
            }
        })
    }

    #[test]
    fn test_add_account() {
        let mut store = AccountStore::default();
        let account = store.add_account(
            "测试账号".to_string(),
            serde_json::json!({"token": "test"}),
            None,
        );

        assert_eq!(store.accounts.len(), 1);
        assert_eq!(store.current, Some(account.id));
    }

    #[test]
    fn antigravity_current_is_independent_and_moves_after_delete() {
        let mut store = AccountStore::default();
        let codex = store.add_account(
            "codex@example.com".to_string(),
            serde_json::json!({"token": "test"}),
            None,
        );
        let google_one = store.add_antigravity_account(
            "google-one@example.com".to_string(),
            serde_json::json!({"provider":"antigravity"}),
            None,
        );
        let google_two = store.add_antigravity_account(
            "google-two@example.com".to_string(),
            serde_json::json!({"provider":"antigravity"}),
            None,
        );

        assert_eq!(store.current.as_deref(), Some(codex.id.as_str()));
        assert_eq!(
            store.settings.current_antigravity_account_id.as_deref(),
            Some(google_one.id.as_str())
        );

        assert!(store.switch_antigravity_to(&codex.id).is_err());
        assert!(store.switch_antigravity_to("missing").is_err());
        store.switch_antigravity_to(&google_two.id).unwrap();
        assert_eq!(store.current.as_deref(), Some(codex.id.as_str()));
        // An older request cannot overwrite a newer manual choice.
        assert!(!store.adopt_antigravity_after_success(&google_one.id, Some(&google_one.id)));
        assert_eq!(
            store.settings.current_antigravity_account_id.as_deref(),
            Some(google_two.id.as_str())
        );
        store.switch_antigravity_to(&google_one.id).unwrap();

        store.delete_account(&google_one.id).unwrap();
        assert_eq!(store.current.as_deref(), Some(codex.id.as_str()));
        assert_eq!(
            store.settings.current_antigravity_account_id.as_deref(),
            Some(google_two.id.as_str())
        );
        let json = serde_json::to_vec(&store).unwrap();
        let restored: AccountStore = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            restored.settings.current_antigravity_account_id,
            store.settings.current_antigravity_account_id
        );
    }

    #[test]
    fn account_expiry_date_can_be_set_and_cleared() {
        let mut store = AccountStore::default();
        let account = store.add_account(
            "月抛账号".to_string(),
            serde_json::json!({"token": "test"}),
            None,
        );

        store
            .update_account(&account.id, None, None, Some("2026-09-30".to_string()))
            .unwrap();
        assert_eq!(
            store.accounts[&account.id].account_expires_at.as_deref(),
            Some("2026-09-30")
        );

        store
            .update_account(&account.id, None, None, Some(String::new()))
            .unwrap();
        assert!(store.accounts[&account.id].account_expires_at.is_none());
    }

    #[test]
    fn account_expiry_date_rejects_invalid_format_without_overwriting() {
        let mut store = AccountStore::default();
        let account = store.add_account(
            "月抛账号".to_string(),
            serde_json::json!({"token": "test"}),
            None,
        );

        let err = store
            .update_account(
                &account.id,
                Some("不应写入".to_string()),
                Some("不应写入".to_string()),
                Some("2026-02-30".to_string()),
            )
            .expect_err("不存在的日期必须被拒绝");
        assert!(err.contains("YYYY-MM-DD"));
        assert_eq!(store.accounts[&account.id].name, "月抛账号");
        assert!(store.accounts[&account.id].notes.is_none());
        assert!(store.accounts[&account.id].account_expires_at.is_none());
    }

    #[test]
    fn old_account_json_defaults_expiry_to_none() {
        let mut store = AccountStore::default();
        let account = store.add_account(
            "兼容旧数据".to_string(),
            serde_json::json!({"token": "test"}),
            None,
        );
        let mut value = serde_json::to_value(&account).unwrap();
        value.as_object_mut().unwrap().remove("account_expires_at");
        value.as_object_mut().unwrap().remove("window_priming");

        let decoded: Account = serde_json::from_value(value).unwrap();
        assert!(decoded.account_expires_at.is_none());
        assert_eq!(decoded.window_priming, WindowPrimingState::default());
    }

    #[test]
    fn window_priming_runtime_watermarks_never_roll_back_from_stale_client() {
        let old_attempt = Utc::now();
        let previous = WindowPrimingState {
            configured: false,
            five_hour_enabled: true,
            weekly_enabled: true,
            bootstrap_request_id: Some("bootstrap-1".to_string()),
            last_bootstrap_request_id: Some("bootstrap-1".to_string()),
            last_five_hour_reset_at: Some(200),
            last_weekly_reset_at: Some(300),
            last_attempt_at: Some(old_attempt),
            last_success_at: Some(old_attempt),
            last_error: Some("server result".to_string()),
        };
        let mut stale_client = WindowPrimingState {
            configured: true,
            // 开关属于用户配置，可以由 client 关闭；运行水位不能回滚。
            five_hour_enabled: false,
            weekly_enabled: false,
            bootstrap_request_id: Some("bootstrap-1".to_string()),
            last_bootstrap_request_id: None,
            last_five_hour_reset_at: Some(100),
            last_weekly_reset_at: None,
            last_attempt_at: None,
            last_success_at: None,
            last_error: None,
        };

        stale_client.merge_runtime_watermarks_from(&previous);
        assert!(!stale_client.enabled());
        assert_eq!(stale_client.last_five_hour_reset_at, Some(200));
        assert_eq!(stale_client.last_weekly_reset_at, Some(300));
        assert_eq!(
            stale_client.last_bootstrap_request_id.as_deref(),
            Some("bootstrap-1")
        );
        assert_eq!(stale_client.last_attempt_at, Some(old_attempt));
        assert_eq!(stale_client.last_success_at, Some(old_attempt));
        assert_eq!(stale_client.last_error.as_deref(), Some("server result"));
    }

    #[test]
    fn sync_rejects_when_email_mismatch_even_if_identity_matches() {
        let mut store = AccountStore::default();
        let local = auth_with_identity("hasbfarthoucapi@mail.com", "acct-1", "rt-a");
        let external = auth_with_identity("xtftbwvfp2025@outlook.com", "acct-1", "rt-b");
        let account = store.add_account("hasbfarthoucapi@mail.com".to_string(), local, None);

        let changed = store.sync_account_from_auth_json(&account.id, external);
        assert!(!changed, "email mismatch must reject sync");
    }

    #[test]
    fn withheld_disk_auth_never_wipes_the_stored_refresh_token() {
        let mut store = AccountStore::default();
        let auth = auth_with_identity("a@example.com", "acct-1", "rt-real");
        let id = store.add_account("a@example.com".to_string(), auth.clone(), None).id;

        let mut disk = auth;
        super::withhold_disk_refresh_token(&mut disk);
        assert!(!disk.to_string().contains("rt-real"));
        assert_eq!(disk["tokens"]["refresh_token"], "");

        assert!(store.sync_account_from_auth_json(&id, disk));
        let account = &store.accounts[&id];
        assert_eq!(account.refresh_token.as_deref(), Some("rt-real"));
        assert_eq!(account.auth_json["tokens"]["refresh_token"], "rt-real");
    }

    #[test]
    fn sync_rejects_when_only_refresh_token_matches_but_identity_differs() {
        let mut store = AccountStore::default();
        let local = auth_with_identity("a@example.com", "acct-local", "rt-same");
        let external = auth_with_identity("a@example.com", "acct-other", "rt-same");
        let account = store.add_account("a@example.com".to_string(), local, None);

        let changed = store.sync_account_from_auth_json(&account.id, external);
        assert!(!changed, "refresh token equality must not be enough");
    }

    /// team 场景 fixture：同一 workspace account_id，但 access_token.sub = 独立 openai user_id。
    fn auth_with_uid(email: &str, account_id: &str, user_id: &str, refresh_token: &str) -> Value {
        let fake_jwt_at = format!(
            "eyJ.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(format!(r#"{{"sub":"{}"}}"#, user_id))
        );
        serde_json::json!({
            "tokens": {
                "account_id": account_id,
                "refresh_token": refresh_token,
                "id_token": make_id_token(email, account_id),
                "access_token": fake_jwt_at,
            }
        })
    }

    #[test]
    fn identity_rejects_team_siblings_sharing_workspace() {
        // 同一 team workspace（account_id 相同）但不同成员（user_id 不同）→ 必须判为不同号，
        // 否则 sync 会把兄弟 seat 的 rt 串过来 → 双方一起被 OpenAI 标 reused 死号。
        let seat_a = auth_with_uid("a@example.com", "ws-1", "user-A", "rt-a");
        let seat_b = auth_with_uid("b@example.com", "ws-1", "user-B", "rt-b");
        assert!(
            !AccountStore::auth_identity_matches(&seat_a, &seat_b),
            "team 同 workspace 不同成员必须判为不同号"
        );
    }

    #[test]
    fn identity_matches_same_seat_relogin() {
        // 同一 seat 重登：account_id + user_id 都相同 → 同号。
        let before = auth_with_uid("a@example.com", "ws-1", "user-A", "rt-old");
        let after = auth_with_uid("a@example.com", "ws-1", "user-A", "rt-new");
        assert!(
            AccountStore::auth_identity_matches(&before, &after),
            "同一 seat 重登必须判为同号"
        );
    }

    #[test]
    fn sync_rejects_team_sibling_auth() {
        // sync 不能把兄弟 seat 的 auth/rt 写到本 seat 上。
        let mut store = AccountStore::default();
        let local = auth_with_uid("a@example.com", "ws-1", "user-A", "rt-a");
        let sibling = auth_with_uid("b@example.com", "ws-1", "user-B", "rt-b");
        let account = store.add_account("a@example.com".to_string(), local, None);
        let changed = store.sync_account_from_auth_json(&account.id, sibling);
        assert!(!changed, "team 兄弟 seat 的 auth 必须被拒绝，防 rt 串号");
    }

    // ===== session-anchor (手机锚) v0.7+ =====

    /// 构造一个 access_token 以 `eyJ` 开头的 OAuth 鉴权 JSON。
    /// 必要：`effective_kind()` 用 `access_token` 前缀派生 kind=ChatgptOauth，
    /// 而 `is_session_anchor` 的前置校验调用的是 `is_chatgpt_oauth()` → effective_kind。
    fn oauth_auth(email: &str, account_id: &str, refresh_token: &str) -> Value {
        let fake_jwt_at = format!(
            "eyJ.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(format!(r#"{{"sub":"{}"}}"#, account_id))
        );
        serde_json::json!({
            "tokens": {
                "account_id": account_id,
                "refresh_token": refresh_token,
                "id_token": make_id_token(email, account_id),
                "access_token": fake_jwt_at,
            }
        })
    }

    #[test]
    fn reauthorize_writes_tokens_back_and_keeps_settings() {
        let mut store = AccountStore::default();
        let a = store.add_account(
            "user@example.com".to_string(),
            oauth_auth("user@example.com", "acct-1", "rt-old"),
            Some("备注".to_string()),
        );
        {
            let acc = store.accounts.get_mut(&a.id).unwrap();
            acc.is_logged_out = true;
            acc.is_token_invalid = true;
            acc.image_priority = 10;
            acc.proxy_node = Some("Self-TYO-Reality-Mux".to_string());
        }
        let fresh = oauth_auth("user@example.com", "acct-1", "rt-new");
        let hit = store
            .reauthorize_oauth_account(&a.id, "USER@example.com", &fresh)
            .unwrap();
        assert_eq!(hit.as_deref(), Some(a.id.as_str()));
        assert_eq!(store.accounts.len(), 1);
        let acc = &store.accounts[&a.id];
        assert!(!acc.is_logged_out && !acc.is_token_invalid);
        assert_eq!(acc.refresh_token.as_deref(), Some("rt-new"));
        assert_eq!(acc.image_priority, 10);
        assert_eq!(acc.notes.as_deref(), Some("备注"));
        assert_eq!(acc.proxy_node.as_deref(), Some("Self-TYO-Reality-Mux"));

        // 登错邮箱：拒绝，不改动原账号
        let other = oauth_auth("other@example.com", "acct-9", "rt-x");
        assert!(store
            .reauthorize_oauth_account(&a.id, "other@example.com", &other)
            .is_err());
        assert_eq!(store.accounts[&a.id].refresh_token.as_deref(), Some("rt-new"));

        // 同邮箱另一个工作区且本地没有：交给调用方新增
        let ws2 = oauth_auth("user@example.com", "acct-2", "rt-ws2");
        assert_eq!(
            store
                .reauthorize_oauth_account(&a.id, "user@example.com", &ws2)
                .unwrap(),
            None
        );
    }

    fn make_oauth_store() -> (AccountStore, String, String) {
        let mut store = AccountStore::default();
        // 两个 OAuth 订阅号 + 一个 Relay
        let a = store.add_account(
            "pro@example.com".to_string(),
            oauth_auth("pro@example.com", "acct-pro", "rt-pro"),
            None,
        );
        let b = store.add_account(
            "free@example.com".to_string(),
            oauth_auth("free@example.com", "acct-free", "rt-free"),
            None,
        );
        (store, a.id, b.id)
    }

    fn add_relay(store: &mut AccountStore, name: &str) -> String {
        let acc = store.add_relay_account(
            name.to_string(),
            "https://example.com".to_string(),
            "sk-fake-key".to_string(),
            None,
            None,
            None,
            None,
            None,
            None,
            Some("responses".to_string()),
            None,
        );
        acc.id
    }

    #[test]
    fn anchor_can_be_set_on_oauth_account() {
        let (mut store, pro_id, _free_id) = make_oauth_store();
        assert!(
            store.session_anchor_id().is_none(),
            "新 store 默认无 anchor"
        );

        store
            .set_session_anchor(&pro_id, true)
            .expect("OAuth 号可以当 anchor");

        assert_eq!(store.session_anchor_id().as_deref(), Some(pro_id.as_str()));
        assert!(store.accounts.get(&pro_id).unwrap().is_session_anchor);
    }

    #[test]
    fn anchor_is_mutually_exclusive() {
        let (mut store, pro_id, free_id) = make_oauth_store();

        store.set_session_anchor(&pro_id, true).unwrap();
        // 切到 free —— pro 的 anchor 必须被清掉
        store.set_session_anchor(&free_id, true).unwrap();

        assert_eq!(store.session_anchor_id().as_deref(), Some(free_id.as_str()));
        assert!(!store.accounts.get(&pro_id).unwrap().is_session_anchor);
        assert!(store.accounts.get(&free_id).unwrap().is_session_anchor);

        let anchor_count = store
            .accounts
            .values()
            .filter(|a| a.is_session_anchor)
            .count();
        assert_eq!(anchor_count, 1, "整个 store 永远 ≤ 1 个 anchor");
    }

    #[test]
    fn anchor_disable_clears_flag() {
        let (mut store, pro_id, _) = make_oauth_store();
        store.set_session_anchor(&pro_id, true).unwrap();
        store.set_session_anchor(&pro_id, false).unwrap();

        assert!(store.session_anchor_id().is_none());
        assert!(!store.accounts.get(&pro_id).unwrap().is_session_anchor);
    }

    #[test]
    fn anchor_rejected_on_relay_account() {
        let mut store = AccountStore::default();
        let relay_id = add_relay(&mut store, "GLM-relay");

        let err = store
            .set_session_anchor(&relay_id, true)
            .expect_err("Relay 号不应该能当 anchor");
        assert!(
            err.contains("ChatGPT 订阅号"),
            "错误消息要解释为什么被拒绝，实际: {}",
            err
        );

        // 状态必须没被污染
        assert!(store.session_anchor_id().is_none());
        assert!(!store.accounts.get(&relay_id).unwrap().is_session_anchor);
    }

    #[test]
    fn anchor_rejected_on_nonexistent_account() {
        let mut store = AccountStore::default();
        let err = store
            .set_session_anchor("not-a-real-id", true)
            .expect_err("不存在的 id 应该返回错");
        assert!(err.contains("不存在"));
    }

    #[test]
    fn should_write_disk_for_without_anchor_is_always_true() {
        let (store, pro_id, free_id) = make_oauth_store();
        assert!(store.should_write_disk_for(&pro_id));
        assert!(store.should_write_disk_for(&free_id));
        assert!(
            store.should_write_disk_for("any-random-id"),
            "无 anchor 时谁都能写盘（旧行为）"
        );
    }

    #[test]
    fn should_write_disk_for_only_allows_anchor_when_set() {
        let (mut store, pro_id, free_id) = make_oauth_store();
        store.set_session_anchor(&pro_id, true).unwrap();

        assert!(
            store.should_write_disk_for(&pro_id),
            "anchor 自己写盘是允许的（保持 disk 是 anchor 镜像）"
        );
        assert!(
            !store.should_write_disk_for(&free_id),
            "非 anchor 号触发的写盘必须被屏蔽"
        );
        assert!(
            !store.should_write_disk_for("random-id"),
            "任何非 anchor id 都被屏蔽"
        );
    }

    #[test]
    fn anchor_survives_clearing_disabled_target() {
        // set_session_anchor(other_id, false) 不应该影响 pro 的 anchor 标记
        let (mut store, pro_id, free_id) = make_oauth_store();
        store.set_session_anchor(&pro_id, true).unwrap();
        store.set_session_anchor(&free_id, false).unwrap();

        assert_eq!(store.session_anchor_id().as_deref(), Some(pro_id.as_str()));
    }

    #[test]
    fn restore_disk_real_expiry_for_anchor_skips_when_no_anchor() {
        let (store, _, _) = make_oauth_store();
        // 无 anchor 时函数返回 Ok(false) —— 表示没动盘，是正确行为
        let did_write = store
            .restore_disk_real_expiry_for_anchor()
            .expect("无 anchor 时不报错");
        assert!(!did_write, "无 anchor 时不该写盘");
    }
}

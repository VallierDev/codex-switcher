//! 统一客户端指纹：出站请求一律呈现 Server（MiniMac）那台机器的 codex 身份。
//!
//! - Server / 本地模式：直接读本机的 codex installation_id、系统版本、codex CLI 版本。
//! - client / solo 模式：定时从 Server 的 `/identity` 拉取，Server 升级 codex 后自动跟上。
//!
//! 值不写死：随 Server 实际环境变化。拉取失败时保留上次成功的值。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::account::AccountStore;

const REFRESH_EVERY: Duration = Duration::from_secs(600);
const TICK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    #[serde(default)]
    pub installation_id: Option<String>,
    /// User-Agent 括号里的系统段，例如 `Mac OS 15.7.4; arm64`。
    #[serde(default)]
    pub os: Option<String>,
    /// codex CLI 版本，例如 `0.173.0`。
    #[serde(default)]
    pub version: Option<String>,
}

fn slot() -> &'static RwLock<Option<Identity>> {
    static S: OnceLock<RwLock<Option<Identity>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(None))
}

/// 当前生效的统一身份；开关关闭或尚未获取时为 None。
pub fn current() -> Option<Identity> {
    slot().read().ok().and_then(|g| g.clone())
}

fn set(value: Option<Identity>) {
    if let Ok(mut g) = slot().write() {
        if *g != value {
            if let Some(v) = value.as_ref() {
                println!(
                    "[Identity] 统一指纹 → installation={} os={} version={}",
                    v.installation_id.as_deref().map_or("-", |s| &s[..s.len().min(8)]),
                    v.os.as_deref().unwrap_or("-"),
                    v.version.as_deref().unwrap_or("-"),
                );
            }
            *g = value;
        }
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(cmd).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 读本机的 codex 身份（Server 侧使用，也是 `/identity` 的返回值）。
pub fn detect_local() -> Identity {
    let codex_home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".codex")));
    let installation_id = codex_home
        .and_then(|h| std::fs::read_to_string(h.join("installation_id")).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let os = if cfg!(target_os = "macos") {
        run("/usr/bin/sw_vers", &["-productVersion"]).map(|v| {
            let arch = run("/usr/bin/uname", &["-m"]).unwrap_or_else(|| "arm64".into());
            format!("Mac OS {v}; {arch}")
        })
    } else {
        None
    };

    // .app 由 launchd 启动，PATH 里通常没有 ~/.local/bin，按常见安装位置逐个找。
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(h) = home() {
        candidates.push(h.join(".local/bin/codex"));
        candidates.push(h.join(".codex/packages/standalone/current/bin/codex"));
    }
    candidates.push("/opt/homebrew/bin/codex".into());
    candidates.push("/usr/local/bin/codex".into());
    let version = candidates
        .iter()
        .filter(|p| p.is_file())
        .find_map(|p| run(p.to_str()?, &["--version"]))
        .and_then(|out| out.split_whitespace().last().map(str::to_string))
        .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()));

    Identity { installation_id, os, version }
}

/// 后台循环：每分钟看一次开关与模式，每 10 分钟刷新一次（模式变化或首次立即刷新）。
pub fn start_refresher(store: Arc<Mutex<AccountStore>>) {
    tauri::async_runtime::spawn(async move {
        let mut last: Option<(Instant, String)> = None;
        loop {
            let snapshot = store.lock().ok().map(|s| {
                (
                    s.settings.client_identity_sync,
                    s.settings.remote_mode.clone(),
                    s.settings.remote_server_url.clone(),
                    s.settings.remote_server_url_fallback.clone(),
                    s.settings.remote_shared_secret.clone(),
                )
            });
            let Some((enabled, mode, primary, fallback, secret)) = snapshot else {
                tokio::time::sleep(TICK).await;
                continue;
            };
            if !enabled {
                set(None);
                last = None;
            } else if last
                .as_ref()
                .map_or(true, |(at, m)| *m != mode || at.elapsed() >= REFRESH_EVERY)
            {
                let follows_server = mode == "client" || mode == "solo";
                if follows_server {
                    if secret.is_empty() {
                        eprintln!("[Identity] {mode} 模式但没有共享密钥，无法同步 Server 指纹");
                    } else {
                        match crate::remote_client::resolve_base_url(&primary, &fallback).await {
                            Ok(base) => match crate::remote_client::fetch_identity(&base, &secret).await {
                                Ok(identity) => {
                                    set(Some(identity));
                                    last = Some((Instant::now(), mode.clone()));
                                }
                                Err(e) => eprintln!("[Identity] 拉取 Server 指纹失败（保留上次值）: {e}"),
                            },
                            Err(e) => eprintln!("[Identity] Server 不可达（保留上次值）: {e}"),
                        }
                    }
                } else {
                    let identity = tokio::task::spawn_blocking(detect_local).await.unwrap_or_default();
                    set(Some(identity));
                    last = Some((Instant::now(), mode.clone()));
                }
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

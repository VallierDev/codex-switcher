//! 后台调度器 - 账号状态同步
//!
//! 策略：
//! - 当前账号：仅按官方 auth.json 回流同步，不主动 refresh
//! - 非活跃账号：由 Switcher 独占执行保活 refresh，并原子回写账号库
//! - 手机锚账号 (v0.7+)：独立 4 min tick，无论 current 是谁都强保活，且把
//!   刷新出来的 token 落盘到 `~/.codex/auth.json`（用 +24h 撒谎 expires_at 让
//!   Codex.app 永远不会自己 refresh，rt 单写者就是本程序）

use crate::account::{Account, AccountStore};
use crate::oauth;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::Emitter;
use tokio::time::Duration;

/// anchor 刷新间隔：4 分钟。
///
/// OpenAI access_token 真实寿命大约 10 min，4 min 留 2.5 倍安全余量。
/// 比这个再短意义不大（rt 旋转有限），更长则不安全。
const ANCHOR_REFRESH_INTERVAL_SECS: u64 = 4 * 60;

#[derive(Debug, Clone)]
struct RefreshTarget {
    id: String,
    name: String,
}

#[derive(Serialize, Clone)]
struct RefreshFailedPayload {
    account_name: String,
    reason: String,
}

/// rt 被其他持有者(本机另一刷新路径 / 手机 Codex.app)抢先轮换 → **瞬时冲突，可恢复**：
/// store 里早已是赢家写回的最新 rt，下一轮用最新 rt 即可自愈。绝不当死号/需重新登录。
pub(crate) fn is_reused_error(reason: &str) -> bool {
    reason.to_lowercase().contains("refresh_token_reused")
}

/// 额度/API 已再次成功时，只清掉可恢复的 RT 轮换冲突历史。
/// `invalid_refresh_token` 等终态不能因为旧 access token 暂时还能查额度就被掩盖。
pub(crate) fn clear_recovered_reused_error(account: &mut Account) -> bool {
    let should_clear = account
        .keepalive
        .last_error
        .as_deref()
        .map(is_reused_error)
        .unwrap_or(false);
    if should_clear {
        account.keepalive.last_error = None;
    }
    should_clear
}

/// 账号停用等真失效（标 is_token_invalid「过期」）。注意 rt 被作废 / session 结束的那批
/// 走 is_logged_out_error（标「需重新登录」），不在这里。
pub(crate) fn is_revoked_error(reason: &str) -> bool {
    let lower = reason.to_lowercase();
    lower.contains("deactivated") || lower.contains("unauthorized")
}

/// 需要重新登录：session 结束 / rt 被作废 / 被顶号——刷新也救不回，只能重登（标 is_logged_out）。
pub(crate) fn is_logged_out_error(reason: &str) -> bool {
    let lower = reason.to_lowercase();
    lower.contains("logged out")
        || lower.contains("signed in to another account")
        || lower.contains("refresh_token_invalidated")
        || lower.contains("refresh_token_expired")
        || lower.contains("invalid_refresh_token")
        || lower.contains("session has ended")
        || lower.contains("session_expired")
        || lower.contains("please log in again")
        || lower.contains("please sign in again")
        || lower.contains("invalid_grant")
}

/// 把旧版本已经记录下来的明确 refresh-token 终态错误回填到账号状态。
/// 纯本地迁移：不发网络请求，也不会再次消费 refresh token。
pub(crate) fn reconcile_persisted_auth_failures(store: &mut AccountStore) -> usize {
    let mut changed = 0usize;
    for account in store.accounts.values_mut() {
        let terminal = account
            .keepalive
            .last_error
            .as_deref()
            .map(is_logged_out_error)
            .unwrap_or(false);
        if terminal && !account.is_logged_out {
            account.is_logged_out = true;
            account.is_token_invalid = false;
            account.keepalive.inactive_refresh_enabled = false;
            changed += 1;
        }
    }
    changed
}

/// 启动后台状态同步调度器
pub fn start(
    store: Arc<Mutex<AccountStore>>,
    app_handle: tauri::AppHandle,
) -> tauri::async_runtime::JoinHandle<()> {
    // 使用 Tauri 的 async runtime 而不是直接 tokio::spawn
    // 因为在 setup() 中调用时 Tokio runtime 可能尚未完全初始化
    tauri::async_runtime::spawn(async move {
        println!("✅ 后台调度器已启动");

        loop {
            let (enabled, interval_minutes, inactive_refresh_days, remote_mode) = {
                let store = store.lock().unwrap();
                (
                    store.settings.background_refresh,
                    store.settings.refresh_interval_minutes,
                    store.settings.inactive_refresh_days,
                    store.settings.remote_mode.clone(),
                )
            };

            if !enabled {
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }

            // client / solo 模式：rt 旋转都交给 Server（solo 是临时模式，最终 rt 仍是
            // Server 唯一 owner）。本机不抢 rt，避免两侧 rotate 冲突让 OpenAI 把 rt 标 reused。
            if matches!(remote_mode.as_str(), "client" | "solo") {
                println!(
                    "[Scheduler] {} 模式：跳过本机保活，rt 由 Server 唯一刷新",
                    remote_mode
                );
                tokio::time::sleep(Duration::from_secs(60)).await;
                continue;
            }

            println!("[Scheduler] 开始后台同步检查...");

            let interval_minutes = if interval_minutes == 0 {
                30
            } else {
                interval_minutes
            };

            let mut store_changed = false;
            let mut has_failure_event = false;

            // 1) 同步当前账号（权威源：~/.codex/auth.json）
            if let Ok(official_auth) = AccountStore::read_codex_auth() {
                let mut store = store.lock().unwrap();
                if let Some(current_id) = store.current.clone() {
                    let local_auth = store.accounts.get(&current_id).map(|a| a.auth_json.clone());

                    if let Some(local_auth) = local_auth {
                        if AccountStore::auth_identity_matches(&local_auth, &official_auth) {
                            if local_auth != official_auth {
                                println!(
                                    "[Scheduler] 当前账号 {} 检测到官方 auth.json 变动，按权威源同步。",
                                    current_id
                                );
                                if store.sync_account_from_auth_json(&current_id, official_auth) {
                                    let _ = store.save();
                                    store_changed = true;
                                    println!("[Scheduler] ✅ 当前账号反向同步成功");
                                }
                            } else {
                                println!(
                                    "[Scheduler] 当前账号 {} 与官方 auth.json 一致。",
                                    current_id
                                );
                            }
                        } else {
                            println!(
                                "[Scheduler] 当前账号 {} 与官方 auth.json 身份不匹配，跳过同步。",
                                current_id
                            );
                        }
                    }
                }
            }

            // 2) 收集应由 Switcher 独占保活的非活跃账号
            let targets: Vec<RefreshTarget> = {
                let store = store.lock().unwrap();
                let current = store.current.as_deref();
                store
                    .accounts
                    .values()
                    .filter(|account| current != Some(account.id.as_str()))
                    // anchor 账号由 start_anchor_refresh 独占保活，这里不碰，
                    // 否则两条循环会对同一把一次性 rt 各刷各的 → reused 冲突
                    .filter(|account| !account.is_session_anchor)
                    // 同 uid 多条只刷主号：次要副本不碰 rt，避免同一 user 的 rt 家族被互相轮废
                    .filter(|account| !store.is_secondary_uid_duplicate(&account.id))
                    .filter(|account| {
                        AccountStore::should_refresh_inactive_account(
                            account,
                            inactive_refresh_days,
                        )
                    })
                    .filter_map(|account| {
                        // 仅作过滤：没 rt 的账号无法保活，跳过；rt 本身由 _fresh 在锁内重读
                        account
                            .refresh_token
                            .clone()
                            .or_else(|| AccountStore::extract_refresh_token(&account.auth_json))?;
                        Some(RefreshTarget {
                            id: account.id.clone(),
                            name: account.name.clone(),
                        })
                    })
                    .collect()
            };

            // 3) 对非活跃账号执行独占保活刷新（随机打乱顺序 + 跨邮箱随机错峰 30~75s）
            let mut targets = targets;
            for i in (1..targets.len()).rev() {
                let j = (rand::random::<u64>() as usize) % (i + 1);
                targets.swap(i, j);
            }
            let mut prev_email: Option<String> = None;
            for (idx, target) in targets.into_iter().enumerate() {
                let cur_email = crate::proxy_nodes::normalize_email_key(&target.name);
                if idx > 0 && prev_email != cur_email {
                    let jitter_secs = 30 + (rand::random::<u64>() % 46);
                    tokio::time::sleep(Duration::from_secs(jitter_secs)).await;
                }
                prev_email = cur_email;
                println!("[Scheduler] 非活跃账号 {} 尝试保活刷新", target.name);

                match oauth::refresh_access_token_locked_fresh(&store, &target.id).await {
                    Ok(tokens) => {
                        let mut store = store.lock().unwrap();
                        if store.current.as_deref() == Some(target.id.as_str()) {
                            // 账号已变为当前，交给官方路径维护
                            continue;
                        }
                        if let Some(account) = store.accounts.get_mut(&target.id) {
                            if !account.keepalive.inactive_refresh_enabled {
                                continue;
                            }
                            AccountStore::apply_refreshed_tokens(
                                account,
                                tokens.access_token,
                                tokens.refresh_token,
                                tokens.id_token,
                                tokens.expires_in,
                            );
                        }
                        store.mark_keepalive_attempt_success(&target.id);
                        let _ = store.save();
                        store_changed = true;
                        println!("[Scheduler] ✅ 非活跃账号 {} 保活刷新成功", target.name);

                        // 记录后台保活系统日志
                        use tauri::Manager;
                        if let Some(logger) =
                            app_handle.try_state::<Arc<crate::switch_log::SwitchLogger>>()
                        {
                            logger.inner().log_switch(
                                None,
                                target.name.clone(),
                                crate::switch_log::SwitchReason::BackgroundKeepalive,
                                None,
                                None,
                            );
                        }
                    }
                    Err(err) => {
                        let reason = err;
                        let mut store = store.lock().unwrap();
                        store.mark_keepalive_attempt_failed(&target.id, reason.clone());
                        // 只有"真失效"才停用保活 + 标记 + 弹窗：
                        //   logged_out / revoked = rt 真的没了 → 需重新登录
                        //   reused = rt 被抢先轮换的瞬时冲突，store 已是最新 rt，下轮自愈 → 绝不停用/不标记
                        //   其它(网络/429/5xx/超时) = 瞬时 → 不标记
                        let fatal = is_logged_out_error(&reason) || is_revoked_error(&reason);
                        if fatal {
                            // 风险保护：真失效才停用该账号的非活跃保活，避免重复消耗。
                            let _ = store.set_inactive_refresh_enabled(&target.id, false);
                            if let Some(account) = store.accounts.get_mut(&target.id) {
                                if is_logged_out_error(&reason) {
                                    account.is_logged_out = true;
                                } else {
                                    account.is_token_invalid = true;
                                }
                            }
                        } else if is_reused_error(&reason) {
                            println!(
                                "[Scheduler] {} 保活遇 rt 轮换冲突(reused)，瞬时跳过，不停用不标记",
                                target.name
                            );
                        }
                        let _ = store.save();
                        has_failure_event = true;
                        println!(
                            "[Scheduler] ❌ 非活跃账号 {} 保活刷新失败: {}",
                            target.name, reason
                        );

                        // reused / 网络瞬时不打扰用户，只有真失效才弹"刷新失败"
                        if fatal {
                            let _ = app_handle.emit(
                                "token-refresh-failed",
                                RefreshFailedPayload {
                                    account_name: target.name,
                                    reason,
                                },
                            );
                        }
                    }
                }
            }

            if store_changed || has_failure_event {
                let _ = app_handle.emit("accounts-updated", ());
            }

            tokio::time::sleep(Duration::from_secs(u64::from(interval_minutes) * 60)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_refresh_token_is_terminal_logged_out_error() {
        let reason = r#"刷新令牌被拒绝: {"error":{"message":"Invalid refresh token.","code":"invalid_refresh_token"}}"#;
        assert!(is_logged_out_error(reason));
        assert!(!is_reused_error(reason));
    }

    #[test]
    fn network_refresh_failure_is_not_terminal_logged_out_error() {
        let reason = "刷新令牌失败: error sending request: operation timed out";
        assert!(!is_logged_out_error(reason));
        assert!(!is_revoked_error(reason));
    }

    #[test]
    fn reused_refresh_token_is_transient_not_logged_out() {
        let reason = r#"{"error":{"code":"refresh_token_reused"}}"#;
        assert!(is_reused_error(reason));
        assert!(!is_logged_out_error(reason));
        assert!(!is_revoked_error(reason));
    }
}

/// 启动手机锚专用刷新循环（v0.7+）。
///
/// **职责**：把 anchor 账号的 access_token / refresh_token 保活，并把刷新结果
/// 原子写盘到 `~/.codex/auth.json`（带 +24h 撒谎 expires_at 字段，让
/// Codex.app 和 codex CLI 都不会自己主动 refresh，rt 旋转的单写者就是这里）。
///
/// **触发条件**：store 里存在 `is_session_anchor = true` 的账号。无 anchor 时此 tick 空转。
///
/// **与 main scheduler 关系**：每个号同时只有一个主动刷新者（按状态分区），互不抢 rt。
/// - main scheduler 的 inactive 保活**显式跳过 anchor 账号**（anchor 由这里独占）
/// - anchor 4 min 跑一次：**anchor == current** 时绝不 rotate（当前号由请求/额度路径维护），
///   只重新落盘 extended_expiry 保护手机；**anchor != current** 时才由这里 rotate + 落盘。
///   注意：OpenAI 的 rt 是一次性轮换，`refresh_access_token` **不是**幂等的——两条路径
///   同时拿各自捕获的旧 rt 去刷必然 reused，所以才要"单刷新者 + 锁内重读最新 rt"。
/// - remote_mode == "client" | "solo" 时跳过：client 由 `start_fast_auth_sync`
///   从 Server 拉；solo 本机虽然跑 codex 但 rt 仍委托 Server（solo 是临时模式）
pub fn start_anchor_refresh(
    store: Arc<Mutex<AccountStore>>,
    app_handle: tauri::AppHandle,
) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        println!("✅ 手机锚保活循环已启动（4 min 间隔，无 anchor 时空转）");
        loop {
            tokio::time::sleep(Duration::from_secs(ANCHOR_REFRESH_INTERVAL_SECS)).await;

            // 1) 取 anchor 信息 + 模式
            let (anchor_id, anchor_name, anchor_rt, remote_mode) = {
                let store = match store.lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                let mode = store.settings.remote_mode.clone();
                match store
                    .session_anchor()
                    .filter(|account| account.is_openai_account())
                {
                    Some(acc) => {
                        let rt = acc
                            .refresh_token
                            .clone()
                            .or_else(|| AccountStore::extract_refresh_token(&acc.auth_json));
                        (Some(acc.id.clone()), acc.name.clone(), rt, mode)
                    }
                    None => (None, String::new(), None, mode),
                }
            };

            let Some(anchor_id) = anchor_id else {
                // 没设 anchor，空转
                continue;
            };

            if matches!(remote_mode.as_str(), "client" | "solo") {
                // client / solo 模式：rt 都委托 Server，本机不抢
                // - client：disk 由 Server 通过 fast_auth_sync 拉
                // - solo：本机自己跑 codex，但 rt 仍走 Server（solo 是临时模式）
                continue;
            }

            let Some(_rt) = anchor_rt else {
                eprintln!(
                    "[AnchorRefresh] anchor 账号 {} 缺 refresh_token，无法保活（需要重新登录）",
                    anchor_name
                );
                continue;
            };

            // 1.5) anchor == current：当前号的 token 已由请求路径/额度刷新按需维护，
            // anchor 这里**绝不再 rotate**（否则就是和它们抢同一把一次性 rt → reused）。
            // 只把当前 token 重新按 +24h extended_expiry 落盘，让手机 Codex.app 不自刷。
            // 真正 rotate 在该号不再是 current（变成"非活跃手机专用号"）时才由这里接手。
            let restamp_value = {
                let s = match store.lock() {
                    Ok(g) => g,
                    Err(_) => continue,
                };
                if s.current.as_deref() == Some(anchor_id.as_str()) {
                    s.accounts
                        .get(&anchor_id)
                        .filter(|acc| acc.is_session_anchor)
                        .map(|acc| acc.to_codex_auth_value())
                } else {
                    None
                }
            };
            if let Some(v) = restamp_value {
                match AccountStore::write_codex_auth_extended_expiry(&v) {
                    Ok(_) => println!(
                        "[AnchorRefresh] anchor {} == current，跳过 rotate，仅按 extended_expiry 落盘保护手机",
                        anchor_name
                    ),
                    Err(e) => eprintln!("[AnchorRefresh] (anchor==current) 落盘失败: {}", e),
                }
                crate::proxy::invalidate_remote_token_cache();
                continue;
            }

            // 2) anchor != current：anchor 是该号唯一保活者，刷新 token
            // （_fresh：锁内重读最新 rt，避免与 proxy 按需刷新撞 reused）
            match oauth::refresh_access_token_locked_fresh(&store, &anchor_id).await {
                Ok(tokens) => {
                    // 3a) 写回 store
                    let auth_value = {
                        let mut store = match store.lock() {
                            Ok(g) => g,
                            Err(_) => continue,
                        };
                        let Some(account) = store.accounts.get_mut(&anchor_id) else {
                            continue;
                        };
                        // 校验 anchor 标记还在（用户可能在 tick 期间取消了 anchor）
                        if !account.is_session_anchor {
                            println!(
                                "[AnchorRefresh] {} 已不是 anchor（用户中途取消），跳过写盘",
                                anchor_name
                            );
                            continue;
                        }
                        AccountStore::apply_refreshed_tokens(
                            account,
                            tokens.access_token,
                            tokens.refresh_token,
                            tokens.id_token,
                            tokens.expires_in,
                        );
                        let v = account.to_codex_auth_value();
                        let _ = store.save();
                        v
                    };

                    // 3b) 写盘（extended_expiry 防 Codex.app 自刷）
                    if let Err(e) = AccountStore::write_codex_auth_extended_expiry(&auth_value) {
                        eprintln!("[AnchorRefresh] 写 ~/.codex/auth.json 失败: {}", e);
                    } else {
                        println!(
                            "[AnchorRefresh] ✅ anchor {} 保活成功 + 已落盘",
                            anchor_name
                        );
                    }
                    crate::proxy::invalidate_remote_token_cache();
                }
                Err(reason) => {
                    eprintln!(
                        "[AnchorRefresh] ❌ anchor {} 保活失败: {}",
                        anchor_name, reason
                    );
                    // reused = rt 被抢先轮换的瞬时冲突（store 已是最新 rt，下轮锁内重读即自愈），
                    // 不是真失效 → 绝不标记/弹窗（这正是 nimeitao 反复"需重新登录、刷新就好"的元凶）。
                    // 只有 logged_out / revoked（rt 真没了，手机 bridge 会跟着断）才标记并提示重登。
                    if is_reused_error(&reason) {
                        println!(
                            "[AnchorRefresh] anchor {} 遇 rt 轮换冲突(reused)，瞬时跳过，不标记",
                            anchor_name
                        );
                    } else if is_logged_out_error(&reason) || is_revoked_error(&reason) {
                        if let Ok(mut store) = store.lock() {
                            if let Some(account) = store.accounts.get_mut(&anchor_id) {
                                if is_logged_out_error(&reason) {
                                    account.is_logged_out = true;
                                } else {
                                    account.is_token_invalid = true;
                                }
                                let _ = store.save();
                            }
                        }
                        let _ = app_handle.emit(
                            "token-refresh-failed",
                            RefreshFailedPayload {
                                account_name: anchor_name.clone(),
                                reason,
                            },
                        );
                    }
                }
            }
        }
    })
}

//! 单号限流：同一个号的在途请求数、每分钟新开请求数、相邻两次开请求的最小间隔。
//!
//! 背景（2026-12-03）：号池被风控降智，日志显示单号「一分钟内开十几到二十个新请求」
//! 很常见。这里把同一个号的突发摊平：超出的请求在本机排队，不报错；排队超时就放行，
//! 宁可多打一次也不让客户端卡死。只管文字请求（HTTP `/responses` 与 WS 每一轮）。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

const WINDOW: Duration = Duration::from_secs(60);
/// 排队最长等待；超过就放行（不占名额），避免客户端无限挂起。
pub const QUEUE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_concurrent: u32,
    pub per_minute: u32,
    pub min_gap: Duration,
}

impl Limits {
    pub fn from_settings(s: &crate::account::AppSettings) -> Option<Self> {
        s.account_limit_enabled.then(|| Self {
            max_concurrent: s.account_limit_max_concurrent.max(1),
            per_minute: s.account_limit_per_minute.max(1),
            min_gap: Duration::from_millis(s.account_limit_min_gap_ms),
        })
    }
}

#[derive(Default)]
struct Account {
    in_flight: u32,
    starts: VecDeque<Instant>,
    next_allowed: Option<Instant>,
    queued: u32,
}

impl Account {
    fn prune(&mut self, now: Instant) {
        while self.starts.front().is_some_and(|t| now.duration_since(*t) >= WINDOW) {
            self.starts.pop_front();
        }
    }

    /// 现在能开就返回 None；不能开返回最早可以再试的时间（None 内层表示要等释放）。
    fn blocked_until(&mut self, now: Instant, limits: Limits) -> Option<Option<Instant>> {
        self.prune(now);
        let mut until: Option<Instant> = None;
        let mut blocked = false;
        if self.in_flight >= limits.max_concurrent {
            blocked = true;
        }
        if self.starts.len() as u32 >= limits.per_minute {
            blocked = true;
            until = self.starts.front().map(|t| *t + WINDOW);
        }
        if let Some(next) = self.next_allowed.filter(|next| now < *next) {
            blocked = true;
            until = Some(until.map_or(next, |u| u.max(next)));
        }
        blocked.then_some(until)
    }
}

struct State {
    accounts: Mutex<HashMap<String, Account>>,
    released: Notify,
}

fn state() -> &'static State {
    static S: OnceLock<State> = OnceLock::new();
    S.get_or_init(|| State { accounts: Mutex::new(HashMap::new()), released: Notify::new() })
}

/// 持有期间占一个在途名额；drop 时归还。
#[derive(Debug)]
pub struct Permit {
    account: String,
}

impl Permit {
    pub fn account(&self) -> &str {
        &self.account
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut map) = state().accounts.lock() {
            if let Some(acc) = map.get_mut(&self.account) {
                acc.in_flight = acc.in_flight.saturating_sub(1);
            }
        }
        state().released.notify_waiters();
    }
}

/// 相邻两次开请求的间隔：min_gap 加 0–50% 抖动，避免节拍过于整齐。
fn gap_with_jitter(min_gap: Duration) -> Duration {
    if min_gap.is_zero() {
        return min_gap;
    }
    let r = (uuid::Uuid::new_v4().as_u128() % 1000) as u64; // 0..999
    min_gap + min_gap.mul_f64(r as f64 / 2000.0)
}

/// 申请一个名额。返回 (permit, 排队毫秒)。排队超时返回 (None, 毫秒)：调用方照常发送。
pub async fn acquire(account: &str, limits: Limits) -> (Option<Permit>, u64) {
    let started = Instant::now();
    let deadline = started + QUEUE_TIMEOUT;
    let mut counted = false;
    loop {
        let notified = state().released.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let now = Instant::now();
        let wait = {
            let Ok(mut map) = state().accounts.lock() else {
                return (None, 0);
            };
            let acc = map.entry(account.to_string()).or_default();
            match acc.blocked_until(now, limits) {
                None => {
                    acc.in_flight += 1;
                    acc.starts.push_back(now);
                    acc.next_allowed = Some(now + gap_with_jitter(limits.min_gap));
                    if counted {
                        acc.queued = acc.queued.saturating_sub(1);
                    }
                    let waited = now.duration_since(started).as_millis() as u64;
                    return (Some(Permit { account: account.to_string() }), waited);
                }
                Some(until) => {
                    if !counted {
                        acc.queued += 1;
                        counted = true;
                    }
                    until
                }
            }
        };
        if now >= deadline {
            if let Ok(mut map) = state().accounts.lock() {
                if let Some(acc) = map.get_mut(account) {
                    acc.queued = acc.queued.saturating_sub(1);
                }
            }
            return (None, now.duration_since(started).as_millis() as u64);
        }
        let sleep_to = wait.map_or(deadline, |t| t.min(deadline));
        tokio::select! {
            _ = &mut notified => {}
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(sleep_to)) => {}
        }
    }
}

/// 选席位用的负载：(在途, 近 60 秒开过的请求数)。
pub fn load(account: &str) -> (u32, u32) {
    let now = Instant::now();
    state()
        .accounts
        .lock()
        .ok()
        .and_then(|mut map| {
            map.get_mut(account).map(|acc| {
                acc.prune(now);
                (acc.in_flight, acc.starts.len() as u32)
            })
        })
        .unwrap_or((0, 0))
}

/// 当前在本机排队的请求总数（并发统计面板用）。
pub fn queued_total() -> u32 {
    state().accounts.lock().map(|map| map.values().map(|a| a.queued).sum()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(max: u32, per_min: u32, gap_ms: u64) -> Limits {
        Limits { max_concurrent: max, per_minute: per_min, min_gap: Duration::from_millis(gap_ms) }
    }

    #[tokio::test]
    async fn concurrency_cap_queues_until_release() {
        let id = "test-limit-concurrency";
        let l = limits(1, 100, 0);
        let (first, waited) = acquire(id, l).await;
        assert!(first.is_some());
        assert_eq!(waited, 0);
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(first);
        });
        let (second, waited) = acquire(id, l).await;
        assert!(second.is_some());
        assert!(waited >= 100, "waited {waited}ms");
        releaser.await.unwrap();
        assert_eq!(load(id).0, 1);
        drop(second);
        assert_eq!(load(id).0, 0);
    }

    #[tokio::test]
    async fn min_gap_spaces_starts() {
        let id = "test-limit-gap";
        let l = limits(10, 100, 200);
        let (a, _) = acquire(id, l).await;
        let (b, waited) = acquire(id, l).await;
        assert!(a.is_some() && b.is_some());
        assert!(waited >= 190, "waited {waited}ms");
        assert_eq!(load(id), (2, 2));
    }

    #[test]
    fn per_minute_cap_blocks_until_window_slides() {
        let mut acc = Account::default();
        let now = Instant::now();
        let l = limits(10, 2, 0);
        acc.starts.push_back(now);
        acc.starts.push_back(now);
        let until = acc.blocked_until(now, l).expect("blocked");
        assert_eq!(until, Some(now + WINDOW));
        assert!(acc.blocked_until(now + WINDOW, l).is_none());
    }
}

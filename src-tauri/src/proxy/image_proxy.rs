//! Request-scoped OAuth image routing. No global switches or text-quota writes.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ImageLimit {
    resets_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit_window_minutes: Option<i64>,
}

/// Upstream image allowance as last reported by `x-codex-*` response headers.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct ImageUsage {
    used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reset_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_minutes: Option<i64>,
    observed_at: i64,
}

/// One header observation; `images` counts Switcher-confirmed outputs in this
/// window up to and including the observed response.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UsageSample {
    at: i64,
    reset_at: i64,
    used_percent: f64,
    images: usize,
    #[serde(default)]
    plan: String,
}

/// The header percent is integral and may lag, so only rises of at least this
/// much are used to infer images per percent.
const MIN_ESTIMATE_PERCENT_DELTA: f64 = 2.0;
/// Rolling windows report a drifting reset; nearby resets belong to one window.
const SAME_WINDOW_RESET_SLACK_SECS: i64 = 15 * 60;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct ImageLimits {
    #[serde(default)]
    accounts: BTreeMap<String, ImageLimit>,
    #[serde(default)]
    successes: BTreeMap<String, Vec<(i64, usize)>>,
    #[serde(default)]
    usage: BTreeMap<String, ImageUsage>,
    #[serde(default)]
    samples: BTreeMap<String, Vec<UsageSample>>,
    #[serde(skip)]
    dispatch_seq: u64,
    #[serde(skip)]
    last_dispatched: BTreeMap<String, u64>,
    #[serde(skip)]
    proxy_cooldowns: BTreeMap<String, i64>,
    #[serde(skip)]
    recent_failures: BTreeMap<String, (u32, i64)>,
    #[serde(skip)]
    in_flight: BTreeMap<String, usize>,
}

#[derive(Clone, Debug)]
pub(super) struct QuotaResetHint {
    weekly_reset_at: Option<i64>,
    weekly_left: f64,
    updated_at: i64,
    is_weekly_only_pro: bool,
}

impl ImageLimits {
    pub(super) fn clear_account(&mut self, id: &str) -> bool {
        let removed_blk = self.accounts.remove(id).is_some();
        let removed_usg = self.usage.remove(id).is_some();
        let removed_cd = self.proxy_cooldowns.remove(id).is_some();
        let removed_fail = self.recent_failures.remove(id).is_some();
        removed_blk || removed_usg || removed_cd || removed_fail
    }

    /// Auto-clear stale weekly image cooldowns when official `/wham/usage` (`cached_quota`)
    /// confirms the account's weekly window has been reset (e.g. via reset credit card or
    /// global reset) and now has >= 50% remaining. Never touches 24h dedicated `imagegen` blocks.
    pub(super) fn reconcile_quota_resets(
        &mut self,
        hints: &BTreeMap<String, QuotaResetHint>,
        now: i64,
    ) -> usize {
        let mut to_clear = Vec::new();
        for (id, hint) in hints {
            let Some(block) = self.accounts.get(id) else {
                continue;
            };
            if block.resets_at <= now {
                continue;
            }
            let observed_at = self.usage.get(id).map(|u| u.observed_at);
            // A block saved without its window length is still a weekly one when, at the time it
            // was observed, it had longer left to run than any 24h dedicated pool could.
            let unknown_window_longer_than_a_day = block.limit_window_minutes.is_none()
                && observed_at.is_some_and(|obs| block.resets_at - obs > 26 * 3600);
            let is_weekly_block = block.limit_window_minutes.is_some_and(|m| m >= 3 * 24 * 60)
                || (hint.is_weekly_only_pro && block.limit_window_minutes.is_none())
                || unknown_window_longer_than_a_day;
            if !is_weekly_block || hint.weekly_left < 50.0 {
                continue;
            }
            let reset_moved_forward = hint
                .weekly_reset_at
                .is_some_and(|r| r > block.resets_at + SAME_WINDOW_RESET_SLACK_SECS);
            let refreshed_after_block = observed_at.is_some_and(|obs| hint.updated_at > obs + 30);
            if reset_moved_forward || refreshed_after_block {
                to_clear.push((id.clone(), hint.weekly_left));
            }
        }
        let count = to_clear.len();
        for (id, left) in to_clear {
            self.clear_account(&id);
            println!(
                "[ImageQuota] 检测到账号 {} 周期已重置（周限额剩余 {:.0}%），自动清除旧生图冷却锁",
                id, left
            );
        }
        count
    }
}

fn quota_reset_hint_for(account: &crate::account::Account) -> Option<QuotaResetHint> {
    let q = account.cached_quota.as_ref()?;
    let updated_at = q.updated_at.timestamp();
    if let Some(reset_at) = q.weekly_reset_at {
        return Some(QuotaResetHint {
            weekly_reset_at: Some(reset_at),
            weekly_left: q.weekly_left,
            updated_at,
            is_weekly_only_pro: false,
        });
    }
    let is_weekly_only_pro = q.primary_window_seconds.is_some_and(|s| s >= 3 * 86400)
        || q.five_hour_label.contains("周");
    if is_weekly_only_pro {
        return Some(QuotaResetHint {
            weekly_reset_at: q.five_hour_reset_at,
            weekly_left: q.five_hour_left,
            updated_at,
            is_weekly_only_pro: true,
        });
    }
    None
}

const PROXY_CONNECT_COOLDOWN_SECS: i64 = 300;
const FORBIDDEN_COOLDOWN_SECS: i64 = 1800;
/// Soft per-account concurrency before spilling burst traffic to other healthy accounts
/// (including 5h shared pool) so a single 24h account never bottlenecks cluster throughput.
const SOFT_CONCURRENCY_PER_ACCOUNT: usize = 3;
/// Pro accounts have ~9x daily image capacity (~1,900/24h); give them full 5-way soft concurrency.
const PRO_SOFT_CONCURRENCY: usize = 5;
/// Push harder on a 24h dedicated account when it is within 2 hours of resetting.
const EXPIRING_SOON_SECS: i64 = 2 * 3600;
const EXPIRING_SOON_SOFT_CONCURRENCY: usize = 5;

struct ImageInFlightGuard<'a> {
    limits: &'a Mutex<ImageLimits>,
    id: String,
}

impl<'a> ImageInFlightGuard<'a> {
    fn from_acquired(limits: &'a Mutex<ImageLimits>, id: &str) -> Self {
        Self {
            limits,
            id: id.to_string(),
        }
    }
}

impl Drop for ImageInFlightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.limits.lock() {
            if let Some(cnt) = guard.in_flight.get_mut(&self.id) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    guard.in_flight.remove(&self.id);
                }
            }
        }
    }
}

/// True when the transport error occurred during SOCKS5/TCP/TLS connect before
/// OpenAI could possibly have accepted the image generation job.
fn is_pre_send_connect_failure(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("tls handshake eof")
        || lower.contains("error trying to connect")
        || lower.contains("tcp connect error")
        || lower.contains("connection refused")
        || lower.contains("socks5")
        || lower.contains("fail-closed")
        || lower.contains("proxy node")
}

fn header_f64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<f64> {
    headers.get(name)?.to_str().ok()?.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn header_i64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<i64> {
    headers.get(name)?.to_str().ok()?.trim().parse::<i64>().ok()
}

/// Only headers describing the image allowance; text-limit headers are ignored.
fn image_usage_from_headers(headers: &reqwest::header::HeaderMap, now: i64) -> Option<ImageUsage> {
    let limit = headers.get("x-codex-active-limit")?.to_str().ok()?;
    if !limit.to_ascii_lowercase().contains("imagegen") {
        return None;
    }
    let used = header_f64(headers, "x-codex-primary-used-percent")?.clamp(0.0, 100.0);
    let reset_at = header_i64(headers, "x-codex-primary-reset-at").or_else(|| {
        header_i64(headers, "x-codex-primary-reset-after-seconds").map(|secs| now + secs)
    });
    Some(ImageUsage {
        used_percent: used,
        reset_at,
        window_minutes: header_i64(headers, "x-codex-primary-window-minutes").filter(|m| *m > 0),
        observed_at: now,
    })
}

const WEEKLY_WINDOW_MIN_MINUTES: i64 = 3 * 24 * 60;

/// Weekly allowance reported by shared-pool (non-imagegen) response headers.
#[derive(Debug, PartialEq)]
struct WeeklyUsage {
    left: f64,
    reset_at: Option<i64>,
    /// Weekly-only Pro reports its weekly window as `primary`.
    is_primary: bool,
}

impl WeeklyUsage {
    fn apply_to(&self, q: &mut crate::account::CachedQuota) {
        let (left, reset_at) = if self.is_primary {
            (&mut q.five_hour_left, &mut q.five_hour_reset_at)
        } else {
            (&mut q.weekly_left, &mut q.weekly_reset_at)
        };
        *left = self.left;
        if self.reset_at.is_some() {
            *reset_at = self.reset_at;
        }
    }
}

/// Pick the weekly window by its length, not by header presence: weekly-only Pro sends a
/// placeholder `secondary-used-percent: 0` with `secondary-window-minutes: 0`.
fn weekly_usage_from_headers(headers: &reqwest::header::HeaderMap, now: i64) -> Option<WeeklyUsage> {
    let is_imagegen_limit = headers
        .get("x-codex-active-limit")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("imagegen"));
    if is_imagegen_limit {
        return None;
    }
    ["secondary", "primary"].into_iter().find_map(|window| {
        let minutes = header_i64(headers, &format!("x-codex-{window}-window-minutes"))?;
        if minutes < WEEKLY_WINDOW_MIN_MINUTES {
            return None;
        }
        let used = header_f64(headers, &format!("x-codex-{window}-used-percent"))?;
        let reset_at = header_i64(headers, &format!("x-codex-{window}-reset-at")).or_else(|| {
            header_i64(headers, &format!("x-codex-{window}-reset-after-seconds")).map(|s| now + s)
        });
        Some(WeeklyUsage {
            left: (100.0 - used).clamp(0.0, 100.0),
            reset_at,
            is_primary: window == "primary",
        })
    })
}

impl ImageLimits {
    pub(super) fn path() -> PathBuf {
        AccountStore::config_path().with_file_name("image-limits.json")
    }

    pub(super) fn load() -> Self {
        Self::load_from(&Self::path())
    }

    fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                eprintln!("[ImageQuota] 无法读取独立生图限额: {error}");
                Self::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("[ImageQuota] 无法读取独立生图限额: {error}");
                Self::default()
            }
        }
    }

    pub(super) fn save_to(&self, path: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
        std::fs::rename(temporary, path).map_err(|e| e.to_string())
    }

    fn blocked_until(&self, id: &str, now: i64) -> Option<i64> {
        let quota_until = self
            .accounts
            .get(id)
            .map(|q| q.resets_at)
            .filter(|t| *t > now);
        let proxy_until = self.proxy_cooldowns.get(id).copied().filter(|t| *t > now);
        match (quota_until, proxy_until) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// The account's own /images allowance is used up (an upstream limit with a future reset).
    /// Proxy-side failure cooldowns do not count: those are not an exhausted pool.
    fn pool_exhausted(&self, id: &str, now: i64) -> bool {
        self.accounts.get(id).is_some_and(|q| q.resets_at > now)
    }

    fn record_proxy_cooldown(&mut self, id: &str, now: i64, secs: i64) {
        let until = now + secs.max(30);
        let entry = self.proxy_cooldowns.entry(id.to_string()).or_insert(until);
        if until > *entry {
            *entry = until;
        }
        let count = self.failures(id, now).saturating_add(1);
        self.recent_failures.insert(id.to_string(), (count, now));
    }

    /// Failures rank an account last, and only a success clears them. They must also expire:
    /// a last-ranked account gets no requests, so it could never succeed its way back in.
    fn failures(&self, id: &str, now: i64) -> u32 {
        self.recent_failures
            .get(id)
            .filter(|(_, at)| now - at < 2 * PROXY_CONNECT_COOLDOWN_SECS)
            .map_or(0, |(count, _)| *count)
    }

    /// The account moved to another exit node; the old node's failures say nothing about it.
    pub(super) fn clear_node_failures(&mut self, id: &str) {
        self.proxy_cooldowns.remove(id);
        self.recent_failures.remove(id);
    }

    fn record(&mut self, id: &str, body: &[u8], headers: &reqwest::header::HeaderMap, now: i64) {
        let info = parse_429_info(body, Some(headers));
        let window = serde_json::from_slice::<serde_json::Value>(body)
            .ok()
            .and_then(|v| find_json_key(&v, "limit_window_minutes").and_then(json_i64));
        let resets_at = info.reset_at.unwrap_or(now + MIN_429_COOLDOWN_SECS);
        // Concurrent stale 429 responses must not shorten an already-known limit.
        let previous = self.accounts.get(id);
        let limit = ImageLimit {
            resets_at: previous.map_or(resets_at, |q| q.resets_at.max(resets_at)),
            limit_window_minutes: window.or_else(|| previous.and_then(|q| q.limit_window_minutes)),
        };
        self.accounts.insert(id.to_string(), limit);
    }

    fn observe_usage(&mut self, id: &str, usage: ImageUsage, images: usize, plan: &str) {
        let now = usage.observed_at;
        if let Some(reset_at) = usage.reset_at {
            let samples = self.samples.entry(id.to_string()).or_default();
            samples.retain(|s| s.at > now - 2 * 86400);
            let carried = samples
                .last()
                .filter(|s| (s.reset_at - reset_at).abs() <= SAME_WINDOW_RESET_SLACK_SECS)
                .map_or(0, |s| s.images);
            samples.push(UsageSample {
                at: now,
                reset_at,
                used_percent: usage.used_percent,
                images: carried + images,
                plan: plan.to_string(),
            });
        }
        self.usage.insert(id.to_string(), usage);
    }

    /// Images per 1% for a plan, from windows whose percent clearly rose.
    fn images_per_percent(&self, plan: &str) -> Option<f64> {
        let (mut images, mut percent) = (0usize, 0.0f64);
        for samples in self.samples.values() {
            let mut start = 0;
            for i in 1..=samples.len() {
                let boundary = i == samples.len()
                    || (samples[i].reset_at - samples[i - 1].reset_at).abs()
                        > SAME_WINDOW_RESET_SLACK_SECS;
                if !boundary {
                    continue;
                }
                let window = &samples[start..i];
                start = i;
                let (Some(first), Some(last)) = (window.first(), window.last()) else { continue };
                if first.plan != plan {
                    continue;
                }
                let delta = last.used_percent - first.used_percent;
                if delta >= MIN_ESTIMATE_PERCENT_DELTA && last.images > first.images {
                    images += last.images - first.images;
                    percent += delta;
                }
            }
        }
        (percent > 0.0).then(|| images as f64 / percent)
    }

    /// Previous 5-hour window confirmed image count for a 5h shared-pool account.
    /// Avoids mixing 24h dedicated-pool plan rates into 5h shared-pool estimates.
    fn prev_5h_window_images(
        &self,
        id: &str,
        reset_at: Option<i64>,
        now: i64,
        exhausted_cur: bool,
    ) -> Option<usize> {
        let events = self.successes.get(id)?;
        const FIVE_HOURS: i64 = 5 * 3600;
        let mut cur_end = reset_at.unwrap_or(now + FIVE_HOURS);
        while cur_end <= now {
            cur_end += FIVE_HOURS;
        }
        let cur_start = cur_end - FIVE_HOURS;
        let prev_start = cur_start - FIVE_HOURS;
        let prev_count: usize = events
            .iter()
            .filter(|(at, _)| *at >= prev_start && *at < cur_start)
            .map(|(_, n)| *n)
            .sum();
        if prev_count > 0 {
            return Some(prev_count);
        }
        if exhausted_cur {
            let cur_count: usize = events
                .iter()
                .filter(|(at, _)| *at >= cur_start && *at <= cur_end)
                .map(|(_, n)| *n)
                .sum();
            if cur_count > 0 {
                return Some(cur_count);
            }
        }
        None
    }

    pub(super) fn snapshot(&self, now: i64) -> serde_json::Value {
        use chrono::TimeZone as _;
        let today_start = chrono::Local
            .timestamp_opt(now, 0)
            .single()
            .and_then(|dt| dt.date_naive().and_hms_opt(0, 0, 0))
            .and_then(|naive| chrono::Local.from_local_datetime(&naive).earliest())
            .map(|dt| dt.timestamp())
            .unwrap_or(now - 86400);
        let mut accounts: BTreeMap<String, serde_json::Value> = self
            .accounts
            .iter()
            .map(|(id, q)| (id.clone(), serde_json::to_value(q).unwrap()))
            .collect();
        for (id, events) in &self.successes {
            let recent: Vec<_> = events.iter().filter(|(at, _)| *at > now - 86400).collect();
            let entry = accounts
                .entry(id.clone())
                .or_insert_with(|| serde_json::json!({}));
            entry["generated_24h"] =
                serde_json::json!(recent.iter().map(|(_, n)| *n).sum::<usize>());
            let generated_today: usize = events
                .iter()
                .filter(|(at, _)| *at >= today_start)
                .map(|(_, n)| *n)
                .sum();
            entry["generated_today"] = serde_json::json!(generated_today);
            // Current 5h window count: align to the active 5h reset_at if known for a 5h pool,
            // otherwise use the trailing 5 hours.
            const FIVE_HOURS: i64 = 5 * 3600;
            let eff_win = self
                .usage
                .get(id)
                .and_then(|u| u.window_minutes)
                .or_else(|| self.accounts.get(id).and_then(|q| q.limit_window_minutes));
            let five_h_start = if eff_win.is_some_and(|m| m > 0 && m <= 360) {
                let mut cur_end = self
                    .usage
                    .get(id)
                    .and_then(|u| u.reset_at)
                    .or_else(|| self.accounts.get(id).map(|q| q.resets_at))
                    .unwrap_or(now + FIVE_HOURS);
                while cur_end <= now {
                    cur_end += FIVE_HOURS;
                }
                cur_end - FIVE_HOURS
            } else {
                now - FIVE_HOURS
            };
            let generated_5h: usize = events
                .iter()
                .filter(|(at, _)| *at >= five_h_start)
                .map(|(_, n)| *n)
                .sum();
            entry["generated_5h"] = serde_json::json!(generated_5h);
            entry["last_success_at"] = serde_json::json!(events.last().map(|(at, _)| at));
        }
        for (id, usage) in &self.usage {
            let entry = accounts
                .entry(id.clone())
                .or_insert_with(|| serde_json::json!({}));
            // A passed reset means the window refilled; the stale percent is not shown.
            let fresh = !usage.reset_at.is_some_and(|reset| now >= reset);
            let used = if fresh { usage.used_percent } else { 0.0 };
            entry["used_percent"] = serde_json::json!(used);
            entry["usage_observed_at"] = serde_json::json!(usage.observed_at);
            entry["usage_fresh"] = serde_json::json!(fresh);
            if let Some(reset) = usage.reset_at.filter(|_| fresh) {
                entry["usage_resets_at"] = serde_json::json!(reset);
            }
            if let Some(window_minutes) = usage.window_minutes {
                entry["usage_window_minutes"] = serde_json::json!(window_minutes);
            }
            let eff_window = usage.window_minutes.or_else(|| {
                self.accounts
                    .get(id)
                    .and_then(|q| q.limit_window_minutes)
            });
            let is_shared_5h = eff_window.is_some_and(|m| m > 0 && m <= 360);
            if is_shared_5h {
                let reset_hint = usage
                    .reset_at
                    .or_else(|| self.accounts.get(id).map(|q| q.resets_at));
                let exhausted_cur =
                    self.accounts.get(id).is_some_and(|q| q.resets_at > now) || used >= 95.0;
                if let Some(prev_win) = self.prev_5h_window_images(id, reset_hint, now, exhausted_cur) {
                    entry["estimated_window_images"] = serde_json::json!(prev_win as i64);
                    entry["estimated_remaining_images"] = serde_json::json!(
                        ((prev_win as f64) * (100.0 - used) / 100.0).max(0.0).floor() as i64
                    );
                }
            } else {
                let plan = self
                    .samples
                    .get(id)
                    .and_then(|s| s.last())
                    .map(|s| s.plan.clone())
                    .unwrap_or_default();
                if let Some(rate) = self.images_per_percent(&plan) {
                    entry["estimated_window_images"] = serde_json::json!((rate * 100.0).round() as i64);
                    entry["estimated_remaining_images"] =
                        serde_json::json!((rate * (100.0 - used)).max(0.0).floor() as i64);
                }
            }
        }
        serde_json::json!({
            "scope": "codex_images",
            "accounts": accounts,
        })
    }

    fn record_success(&mut self, id: &str, count: usize, now: i64) {
        self.proxy_cooldowns.remove(id);
        self.recent_failures.remove(id);
        if count == 0 {
            return;
        }
        // An accepted job can finish after a concurrent 429; keep future limits.
        if self.blocked_until(id, now).is_none() {
            self.accounts.remove(id);
        }
        let events = self.successes.entry(id.to_string()).or_default();
        events.retain(|(at, _)| *at > now - 86400);
        events.push((now, count));
    }

    fn fresh_used_percent(&self, id: &str, now: i64) -> f64 {
        match self.usage.get(id) {
            Some(u) if !u.reset_at.is_some_and(|reset| now >= reset) => u.used_percent,
            _ => 0.0,
        }
    }

    fn generated_24h(&self, id: &str, now: i64) -> usize {
        self.successes.get(id).map_or(0, |events| {
            events
                .iter()
                .filter(|(at, _)| *at > now - 86400)
                .map(|(_, n)| *n)
                .sum()
        })
    }

    /// True when an account has an active window (24h dedicated or 5h shared)
    /// expiring within `EXPIRING_SOON_SECS`, so remaining quota should be drained
    /// before it resets and goes to waste.
    fn expiring_soon_reset_at(&self, id: &str, now: i64) -> Option<i64> {
        let reset = self.usage.get(id).and_then(|u| u.reset_at)?;
        (reset > now && reset - now <= EXPIRING_SOON_SECS).then_some(reset)
    }

    /// Lower key = preferred for the next image request:
    /// 1) fewer consecutive recent failures (broken/403/timeout accounts never starve healthy ones)
    /// 2) not yet at soft concurrency cap (0 = has headroom, 1 = saturated -> spill burst to idle accounts)
    /// 3) higher `image_priority` first (e.g. +10 burn-first disposable Plus -> 0 normal -> -10 backup)
    /// 4) expiring soon (0 = active 24h/5h window resets within 2h -> drain before reset, 1 = normal)
    /// 5) among expiring-soon: soonest `reset_at` first
    /// 6) lower relative concurrency load (`in_flight * 1000 / soft_cap`): spreads work across all idle
    ///    accounts (24h, Pro weekly, and 5h shared alike) and naturally gives Pro a 5:3 share vs Team/Plus
    /// 7) lower fresh `used_percent` (tenths of a percent) so fresher accounts catch up
    /// 8) fewer confirmed images in the last 24h (handles accounts without usage headers)
    /// 9) least recently dispatched (round-robin tie-breaker)
    fn balance_key_with_limits(
        &self,
        id: &str,
        priority: i32,
        max_concurrency: Option<u32>,
        now: i64,
    ) -> (u32, u8, i32, u8, i64, u32, u32, usize, u64) {
        let failures = self.failures(id, now);
        let expiring_reset = self.expiring_soon_reset_at(id, now);
        let expiring_soon = u8::from(expiring_reset.is_none());
        let expiring_order = expiring_reset.unwrap_or(0);
        let in_flight = self.in_flight.get(id).copied().unwrap_or(0);
        let is_pro = self
            .samples
            .get(id)
            .and_then(|s| s.last())
            .is_some_and(|s| s.plan.eq_ignore_ascii_case("pro"));
        let mut soft_cap = if is_pro || priority > 0 {
            PRO_SOFT_CONCURRENCY
        } else if expiring_reset.is_some() {
            EXPIRING_SOON_SOFT_CONCURRENCY
        } else {
            SOFT_CONCURRENCY_PER_ACCOUNT
        };
        if let Some(cap) = max_concurrency.filter(|&v| v > 0) {
            soft_cap = soft_cap.min(cap as usize);
        }
        let saturated = u8::from(in_flight >= soft_cap);
        let priority_rank = priority.saturating_neg();
        let load_permille = (in_flight.saturating_mul(1000) / soft_cap.max(1)) as u32;
        let used_tenths = (self.fresh_used_percent(id, now).clamp(0.0, 100.0) * 10.0).round() as u32;
        let generated = self.generated_24h(id, now);
        let last_seq = self.last_dispatched.get(id).copied().unwrap_or(0);
        (
            failures,
            saturated,
            priority_rank,
            expiring_soon,
            expiring_order,
            load_permille,
            used_tenths,
            generated,
            last_seq,
        )
    }

    fn mark_dispatched(&mut self, id: &str) {
        self.dispatch_seq = self.dispatch_seq.saturating_add(1);
        self.last_dispatched.insert(id.to_string(), self.dispatch_seq);
    }
}

fn output_image_count(body: &[u8]) -> usize {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("data").and_then(|v| v.as_array()).cloned())
        .map(|data| {
            data.iter()
                .filter(|image| {
                    ["b64_json", "url"].iter().any(|key| {
                        image
                            .get(key)
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| !s.is_empty())
                    })
                })
                .count()
        })
        .unwrap_or(0)
}

async fn successful_response(
    state: &ProxyState,
    id: &str,
    response: reqwest::Response,
    mut attempt: crate::image_history::Attempt,
) -> Response<ProxyBody> {
    let json = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/json"));
    if !json {
        attempt.finish("unknown", Some(response.status().as_u16()), 0, None, None);
        return build_stream_response(response, Some(state.tracker.clone()), None, None);
    }
    let status = response.status();
    let headers = response.headers().clone();
    let body = match response.bytes().await {
        Ok(body) => body,
        Err(_) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                "生图连接中断，结果未知；未自动重发",
            )
        }
    };
    let count = output_image_count(&body);
    attempt.finish(
        if count > 0 { "success" } else { "unknown" },
        Some(status.as_u16()),
        count as u64,
        None,
        None,
    );
    let now = Utc::now().timestamp();
    let usage = image_usage_from_headers(&headers, now);
    // Keep weekly cached_quota fresh from shared-pool headers so per-account `min_weekly_left_pct`
    // reserves stop immediately at the threshold instead of waiting for background polling.
    if let Some(weekly) = weekly_usage_from_headers(&headers, now) {
        if let Ok(mut store) = state.store.lock() {
            if let Some(q) = store
                .accounts
                .get_mut(id)
                .and_then(|a| a.cached_quota.as_mut())
            {
                weekly.apply_to(q);
            }
        }
    }
    let plan = account_plan(state, id);
    if let Ok(mut limits) = state.image_limits.lock() {
        limits.record_success(id, count, now);
        if let Some(usage) = usage {
            limits.observe_usage(id, usage, count, &plan);
        }
        if count > 0 {
            if let Err(error) = limits.save_to(&ImageLimits::path()) {
                eprintln!("[ImageQuota] 保存失败: {error}");
            }
            println!("[ImageQuota] account={} generated={} confirmed images; text quota/current unchanged", id, count);
        }
    }
    let mut builder = Response::builder().status(status);
    for (key, value) in &headers {
        if !matches!(
            key.as_str(),
            "transfer-encoding" | "content-length" | "connection"
        ) && !super::is_private_upstream_response_header(key.as_str())
        {
            builder = builder.header(key, value);
        }
    }
    builder.body(full_body(body)).unwrap()
}

fn account_plan(state: &ProxyState, id: &str) -> String {
    state
        .store
        .lock()
        .ok()
        .and_then(|s| s.accounts.get(id).and_then(|a| a.cached_quota.as_ref()).map(|q| q.plan_type.to_lowercase()))
        .unwrap_or_default()
}

fn history_template(
    state: &ProxyState,
    request_id: &str,
    id: &str,
    path: &str,
    headers: &hyper::HeaderMap,
    body: &Bytes,
) -> crate::image_history::ImageEvent {
    let (name, plan) = state
        .store
        .lock()
        .ok()
        .and_then(|s| {
            s.accounts.get(id).map(|a| {
                (
                    a.name.clone(),
                    a.cached_quota
                        .as_ref()
                        .map(|q| q.plan_type.clone())
                        .unwrap_or_default(),
                )
            })
        })
        .unwrap_or_else(|| (id.to_string(), String::new()));
    let json = serde_json::from_slice::<serde_json::Value>(body).ok();
    // Only explicitly allowlisted metadata. Never log prompts, refs, auth or raw errors.
    let field = |key: &str| {
        json.as_ref()
            .and_then(|v| v.get(key))
            .and_then(|v| v.as_str())
            .map(|s| s.chars().take(100).collect::<String>())
    };
    let task = headers
        .get("x-task-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 30 && v.chars().all(|c| c.is_ascii_digit() || c == '-'))
        .map(str::to_string);
    crate::image_history::ImageEvent {
        event_id: uuid::Uuid::new_v4().to_string(),
        timestamp: Utc::now().timestamp(),
        request_id: request_id.into(),
        attempt_id: String::new(),
        account_id: id.into(),
        account_name: name,
        plan,
        model: field("model").unwrap_or_default(),
        operation: if path.contains("/edits") {
            "edits"
        } else {
            "generations"
        }
        .into(),
        outcome: String::new(),
        images: 0,
        status: None,
        duration_ms: None,
        resets_at: None,
        limit_window_minutes: None,
        task_id: task,
        quality: field("quality"),
        size: field("size"),
        source: "proxy".into(),
    }
}

async fn observed_forward(
    state: &ProxyState,
    method: &Method,
    url: &str,
    headers: &reqwest::header::HeaderMap,
    body: &Bytes,
    token: &str,
    template: crate::image_history::ImageEvent,
) -> Result<(reqwest::Response, crate::image_history::Attempt), String> {
    let mut attempt = crate::image_history::Attempt::start(template);
    match forward_with_token(state, method, url, headers, body, token).await {
        Ok(response) => Ok((response, attempt)),
        Err(error) => {
            attempt.finish("unknown", None, 0, None, None);
            Err(error)
        }
    }
}

/// Only whole /images path segments; never route images embedded in Responses.
pub(super) fn is_image_path(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or(path);
    let p = p.strip_prefix("/v1").unwrap_or(p);
    let p = p
        .strip_prefix("/backend-api/codex")
        .or_else(|| p.strip_prefix("/codex"))
        .unwrap_or(p);
    p == "/images" || p.starts_with("/images/")
}

fn upstream_path(path: &str) -> &str {
    let p = path.strip_prefix("/v1").unwrap_or(path);
    p.strip_prefix("/backend-api/codex")
        .or_else(|| p.strip_prefix("/codex"))
        .unwrap_or(p)
}

pub(super) fn uses_chatgpt_pool(
    state: &ProxyState,
    body: &[u8],
    headers: &hyper::HeaderMap,
) -> bool {
    let hard = resolve_hard_route(state, body, headers).map(|(_, id)| id);
    state.store.lock().ok().is_some_and(|store| {
        hard.as_ref()
            .or(store.current.as_ref())
            .and_then(|id| store.accounts.get(id))
            .is_some_and(|a| a.is_chatgpt_oauth())
    })
}

/// Auth/workspace flags remain authoritative, but text-window percentages are
/// deliberately not used: a generic image 429 may have zeroed that cache before upgrade.
fn candidates(store: &AccountStore, hard: Option<&str>) -> Vec<String> {
    let now = Utc::now().timestamp();
    let mut accounts: Vec<_> = store
        .accounts
        .values()
        .filter(|a| {
            if !a.is_chatgpt_oauth() {
                return false;
            }
            if let Some(id) = hard {
                return a.id == id;
            }
            a.image_auto_switch_enabled
                && !a.is_banned
                && !a.is_logged_out
                && !a.is_token_invalid
                && !a.weekly_reserve_reached(now)
                && !a
                    .cached_quota
                    .as_ref()
                    .and_then(|q| q.desktop_gate.as_ref())
                    .is_some_and(crate::usage::DesktopUsageGate::workspace_blocked)
                // ChatGPT Free accounts cannot call /codex/images/* (upstream returns 403).
                && !a
                    .cached_quota
                    .as_ref()
                    .is_some_and(|q| q.plan_type.eq_ignore_ascii_case("free"))
        })
        .collect();
    // Image quota is an independent pool from text/Codex.app quota, so session
    // anchors participate equally in image generation rather than being parked last.
    accounts.sort_by_key(|a| (store.current.as_deref() != Some(a.id.as_str()), a.id.clone()));
    accounts.into_iter().map(|a| a.id.clone()).collect()
}

#[cfg(test)]
fn select(
    limits: &ImageLimits,
    ids: &[String],
    tried: &HashSet<String>,
    now: i64,
) -> Option<String> {
    select_balanced(limits, ids, tried, now)
}

#[cfg(test)]
fn select_balanced(
    limits: &ImageLimits,
    ids: &[String],
    tried: &HashSet<String>,
    now: i64,
) -> Option<String> {
    select_balanced_with_limits(limits, ids, &BTreeMap::new(), &BTreeMap::new(), tried, now)
}

#[cfg(test)]
fn select_balanced_with_priorities(
    limits: &ImageLimits,
    ids: &[String],
    priorities: &BTreeMap<String, i32>,
    tried: &HashSet<String>,
    now: i64,
) -> Option<String> {
    select_balanced_with_limits(limits, ids, priorities, &BTreeMap::new(), tried, now)
}

fn is_at_hard_concurrency_cap(
    limits: &ImageLimits,
    id: &str,
    max_concurrencies: &BTreeMap<String, Option<u32>>,
) -> bool {
    let Some(cap) = max_concurrencies.get(id).copied().flatten().filter(|&v| v > 0) else {
        return false;
    };
    limits.in_flight.get(id).copied().unwrap_or(0) >= cap as usize
}

fn select_balanced_with_limits(
    limits: &ImageLimits,
    ids: &[String],
    priorities: &BTreeMap<String, i32>,
    max_concurrencies: &BTreeMap<String, Option<u32>>,
    tried: &HashSet<String>,
    now: i64,
) -> Option<String> {
    ids.iter()
        .enumerate()
        .filter(|(_, id)| {
            !tried.contains(*id)
                && limits.blocked_until(id, now).is_none()
                && !is_at_hard_concurrency_cap(limits, id, max_concurrencies)
        })
        .min_by_key(|(idx, id)| {
            let prio = priorities.get(*id).copied().unwrap_or(0);
            let max_c = max_concurrencies.get(*id).copied().flatten();
            (limits.balance_key_with_limits(id, prio, max_c, now), *idx)
        })
        .map(|(_, id)| id.clone())
}

fn exhausted(limits: &ImageLimits, ids: &[String], now: i64) -> Response<ProxyBody> {
    let next = ids
        .iter()
        .filter_map(|id| limits.accounts.get(id))
        .filter(|q| q.resets_at > now)
        .min_by_key(|q| q.resets_at);
    let reset = next.map(|q| q.resets_at);
    let body = serde_json::json!({"error": {
        "type": "usage_limit_reached", "code": "image_usage_limit_reached",
        "message": "[Codex Switcher] 生图账号当前均受限；文本额度与会话不受此生图冷却影响。",
        "scope": "codex_images", "resets_at": reset,
        "resets_in_seconds": reset.map(|t| t - now),
        "limit_window_minutes": next.and_then(|q| q.limit_window_minutes),
    }});
    let mut response = Response::builder()
        .status(429)
        .header("content-type", "application/json");
    if let Some(reset) = reset {
        response = response.header("retry-after", (reset - now).to_string());
    }
    response
        .body(full_body(Bytes::from(body.to_string())))
        .unwrap()
}

/// Fetch/refresh this account only. Never adopt remote current or write disk auth.
pub(super) async fn token(state: &ProxyState, id: &str, refresh: bool) -> Result<String, String> {
    let (mode, primary, fallback, secret, local, rt) = {
        let store = state.store.lock().map_err(|e| e.to_string())?;
        let a = store.accounts.get(id).ok_or("生图账号不存在")?;
        (
            store.settings.remote_mode.clone(),
            store.settings.remote_server_url.clone(),
            store.settings.remote_server_url_fallback.clone(),
            store.settings.remote_shared_secret.clone(),
            AccountStore::extract_access_token(&a.auth_json),
            a.refresh_token
                .clone()
                .or_else(|| AccountStore::extract_refresh_token(&a.auth_json)),
        )
    };
    if matches!(mode.as_str(), "client" | "solo") && !secret.is_empty() {
        if !refresh {
            if let Some((token, true)) = remote_token_cache_get(id) {
                return Ok(token);
            }
        }
        match crate::remote_client::resolve_base_url(&primary, &fallback).await {
            Ok(base) => {
                let result = if refresh {
                    crate::remote_client::refresh_token_now(&base, &secret, id).await
                } else {
                    crate::remote_client::fetch_token(&base, &secret, id).await
                };
                if let Ok(remote) = result {
                    let token = AccountStore::extract_access_token(&remote.auth_json)
                        .ok_or("Server 生图账号缺 Token")?;
                    if let Ok(mut store) = state.store.lock() {
                        store.sync_account_from_auth_json(id, remote.auth_json);
                        let _ = store.save();
                    }
                    remote_token_cache_put(id, &token, true);
                    return Ok(token);
                }
            }
            Err(_) => {}
        }
        // RT rotation remains exclusively on Server. Network errors never mark auth invalid.
        if refresh {
            return Err("Server 生图 Token 刷新暂不可用".into());
        }
    } else if refresh {
        let rt = rt.ok_or("生图账号缺 refresh_token")?;
        let fresh = crate::oauth::refresh_access_token_locked(id, &rt).await?;
        let token = fresh.access_token.clone();
        let mut store = state.store.lock().map_err(|e| e.to_string())?;
        if let Some(a) = store.accounts.get_mut(id) {
            AccountStore::apply_refreshed_tokens(
                a,
                fresh.access_token,
                fresh.refresh_token,
                fresh.id_token,
                fresh.expires_in,
            );
            let _ = store.save();
        }
        return Ok(token);
    }
    local.ok_or_else(|| "生图账号缺 access_token".into())
}

pub(super) async fn handle(
    state: &ProxyState,
    method: &Method,
    path: &str,
    headers: &hyper::HeaderMap,
    body: &Bytes,
) -> Response<ProxyBody> {
    let (remote_mode, direct) = match state.store.lock() {
        Ok(s) => (
            s.settings.remote_mode.clone(),
            s.settings.client_direct_upstream,
        ),
        Err(_) => return error_response(StatusCode::SERVICE_UNAVAILABLE, "账号锁不可用"),
    };
    if remote_mode == "client" && !direct {
        // The Server owns image selection. Never use text's /switch silent retry.
        return match forward_to_server_parts(state, method, path, headers, body).await {
            Ok(response) => build_stream_response(response, None, None, None),
            Err(_) => error_response(
                StatusCode::BAD_GATEWAY,
                "生图 Server 暂不可达；未重复发送请求",
            ),
        };
    }
    let hard = resolve_hard_route(state, body, headers).map(|(_, id)| id);
    let (ids, priorities, max_concurrencies, quota_hints) = match state.store.lock() {
        Ok(store) => {
            let ids = candidates(&store, hard.as_deref());
            let priorities: BTreeMap<String, i32> = ids
                .iter()
                .map(|id| {
                    (
                        id.clone(),
                        store.accounts.get(id).map_or(0, |a| a.image_priority),
                    )
                })
                .collect();
            let max_concurrencies: BTreeMap<String, Option<u32>> = ids
                .iter()
                .map(|id| {
                    (
                        id.clone(),
                        store
                            .accounts
                            .get(id)
                            .and_then(|a| a.image_max_concurrency),
                    )
                })
                .collect();
            let quota_hints: BTreeMap<String, QuotaResetHint> = ids
                .iter()
                .filter_map(|id| {
                    store
                        .accounts
                        .get(id)
                        .and_then(quota_reset_hint_for)
                        .map(|h| (id.clone(), h))
                })
                .collect();
            (ids, priorities, max_concurrencies, quota_hints)
        }
        Err(_) => return error_response(StatusCode::SERVICE_UNAVAILABLE, "账号锁不可用"),
    };
    if ids.is_empty() {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "没有可用的 ChatGPT 生图账号",
        );
    }
    let (url, host) = get_upstream(true, None, upstream_path(path));
    let upstream_headers = headers_without_turn_state(&build_upstream_headers(headers, &host));
    let mut tried = HashSet::new();
    let request_id = uuid::Uuid::new_v4().to_string();
    let mut last_auth_error = None;
    let mut last_connect_error = None;
    let mut concurrency_wait_ms: u64 = 0;
    const MAX_CONCURRENCY_WAIT_MS: u64 = 60_000;
    let mut reconciled = false;
    let mut org_tpm_retries: u32 = 0;
    const MAX_ORG_TPM_RETRIES: u32 = 8;
    // Parallel text-quota lane: share load with /images instead of waiting for every pool to
    // run out. Hard-routed requests keep their account. A failure falls through to /images.
    if hard.is_none() {
        if let Some(resp) =
            try_responses_fallback(state, path, headers, body, &ids, &request_id, true).await
        {
            return resp;
        }
    }
    loop {
        let (next_id, wait_for_cap) = match state.image_limits.lock() {
            Ok(mut limits) => {
                let now = Utc::now().timestamp();
                if !reconciled {
                    reconciled = true;
                    if limits.reconcile_quota_resets(&quota_hints, now) > 0 {
                        let _ = limits.save_to(&ImageLimits::path());
                    }
                }
                if let Some(id) = select_balanced_with_limits(
                    &limits,
                    &ids,
                    &priorities,
                    &max_concurrencies,
                    &tried,
                    now,
                ) {
                    limits.mark_dispatched(&id);
                    *limits.in_flight.entry(id.clone()).or_insert(0) += 1;
                    (Some(id), false)
                } else {
                    let has_capped = ids.iter().any(|id| {
                        !tried.contains(id)
                            && limits.blocked_until(id, now).is_none()
                            && is_at_hard_concurrency_cap(&limits, id, &max_concurrencies)
                    });
                    (None, has_capped)
                }
            }
            Err(_) => return error_response(StatusCode::SERVICE_UNAVAILABLE, "生图限额锁不可用"),
        };
        if next_id.is_none() && wait_for_cap && concurrency_wait_ms < MAX_CONCURRENCY_WAIT_MS {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            concurrency_wait_ms += 300;
            continue;
        }
        let Some(id) = next_id else {
            if let Some(err_resp) = last_connect_error {
                return err_resp;
            }
            if let Some(err_resp) = last_auth_error {
                return err_resp;
            }
            if let Some(resp) =
                try_responses_fallback(state, path, headers, body, &ids, &request_id, false).await
            {
                return resp;
            }
            return match state.image_limits.lock() {
                Ok(limits) => {
                    let now = Utc::now().timestamp();
                    let mut event = history_template(
                        state,
                        &request_id,
                        if ids.len() == 1 { &ids[0] } else { "" },
                        path,
                        headers,
                        body,
                    );
                    if event.account_id.is_empty() {
                        event.account_name = "Account pool".into();
                    }
                    event.outcome = "local_block".into();
                    event.status = Some(429);
                    event.resets_at = ids
                        .iter()
                        .filter_map(|id| limits.blocked_until(id, now))
                        .min();
                    crate::image_history::append(&event);
                    exhausted(&limits, &ids, now)
                }
                Err(_) => error_response(StatusCode::SERVICE_UNAVAILABLE, "生图限额锁不可用"),
            };
        };
        tried.insert(id.clone());
        let _in_flight_guard = ImageInFlightGuard::from_acquired(&state.image_limits, &id);
        let access_token = match token(state, &id, false).await {
            Ok(token) => token,
            Err(_) => {
                last_auth_error = Some(error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "生图 Token 暂不可用",
                ));
                continue;
            }
        };
        let template = history_template(state, &request_id, &id, path, headers, body);
        let (mut response, mut attempt) = match observed_forward(
            state,
            method,
            &url,
            &upstream_headers,
            body,
            &access_token,
            template.clone(),
        )
        .await
        {
            Ok(response) => response,
            Err(err) if is_pre_send_connect_failure(&err) && hard.is_none() => {
                let now = Utc::now().timestamp();
                if let Ok(mut limits) = state.image_limits.lock() {
                    limits.record_proxy_cooldown(&id, now, PROXY_CONNECT_COOLDOWN_SECS);
                }
                eprintln!(
                    "[ImageQuota] account={} 代理/TLS 握手失败（未发往上游），冷却 {}s 并切下一个健康号: {}",
                    id, PROXY_CONNECT_COOLDOWN_SECS, err
                );
                last_connect_error = Some(error_response(
                    StatusCode::BAD_GATEWAY,
                    "生图连接中断，结果未知；未自动重发",
                ));
                continue;
            }
            // Unknown outcome: no automatic replay of a potentially accepted image job.
            Err(_) => {
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    "生图连接中断，结果未知；未自动重发",
                )
            }
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED && hard.is_none() {
            attempt.finish("http_error", Some(401), 0, None, None);
            if let Ok(fresh) = token(state, &id, true).await {
                let next = match observed_forward(
                    state,
                    method,
                    &url,
                    &upstream_headers,
                    body,
                    &fresh,
                    template,
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        return error_response(
                            StatusCode::BAD_GATEWAY,
                            "生图连接中断，结果未知；未自动重发",
                        )
                    }
                };
                response = next.0;
                attempt = next.1;
            }
        }
        if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
            if response.status() == reqwest::StatusCode::UNAUTHORIZED && hard.is_none() {
                attempt.finish("http_error", Some(401), 0, None, None);
                let now = Utc::now().timestamp();
                if let Ok(mut limits) = state.image_limits.lock() {
                    limits.record_proxy_cooldown(&id, now, PROXY_CONNECT_COOLDOWN_SECS);
                }
                last_auth_error = Some(build_stream_response(response, None, None, None));
                continue;
            }
            if response.status() == reqwest::StatusCode::FORBIDDEN && hard.is_none() {
                attempt.finish("http_error", Some(403), 0, None, None);
                let now = Utc::now().timestamp();
                if let Ok(mut limits) = state.image_limits.lock() {
                    limits.record_proxy_cooldown(&id, now, FORBIDDEN_COOLDOWN_SECS);
                }
                eprintln!(
                    "[ImageQuota] account={} 返回 403 Forbidden，冷却 {}s 并切下一个健康号",
                    id, FORBIDDEN_COOLDOWN_SECS
                );
                last_auth_error = Some(build_stream_response(response, None, None, None));
                continue;
            }
            if response.status().is_success() {
                return successful_response(state, &id, response, attempt).await;
            }
            attempt.finish(
                "http_error",
                Some(response.status().as_u16()),
                0,
                None,
                None,
            );
            return build_stream_response(response, Some(state.tracker.clone()), None, None);
        }
        let response_headers = response.headers().clone();
        let raw = match response.bytes().await {
            Ok(raw) => raw,
            Err(_) => {
                return error_response(StatusCode::BAD_GATEWAY, "无法读取生图 429；未自动重发")
            }
        };
        let lower = String::from_utf8_lossy(&raw).to_lowercase();
        if let Some(retry_ms) = org_tpm_retry_ms(&lower) {
            attempt.finish("capacity", Some(429), 0, None, None);
            if org_tpm_retries < MAX_ORG_TPM_RETRIES {
                org_tpm_retries += 1;
                tried.remove(&id);
                drop(_in_flight_guard);
                tokio::time::sleep(org_tpm_backoff(retry_ms)).await;
                continue;
            }
            eprintln!("[ImageQuota] account={} 上游全局 TPM 拥堵，已重试 {} 次仍满，退回客户端", id, org_tpm_retries);
            return Response::builder()
                .status(429)
                .header("content-type", "application/json")
                .header("retry-after", "2")
                .body(full_body(raw))
                .unwrap();
        }
        // Capacity is global, not an exhausted image allowance. Do not sweep the pool.
        let capacity = matches_global_capacity(&lower) || lower.contains("slow_down");
        let info = parse_429_info(&raw, Some(&response_headers));
        let window = serde_json::from_slice::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| find_json_key(&v, "limit_window_minutes").and_then(json_i64));
        attempt.finish(
            if capacity { "capacity" } else { "rate_limited" },
            Some(429),
            0,
            info.reset_at,
            window,
        );
        if capacity {
            let mut builder = Response::builder()
                .status(429)
                .header("content-type", "application/json");
            if let Some(retry) = response_headers.get("retry-after") {
                builder = builder.header("retry-after", retry);
            }
            return builder.body(full_body(raw)).unwrap();
        }
        let plan = account_plan(state, &id);
        if let Ok(mut limits) = state.image_limits.lock() {
            let now = Utc::now().timestamp();
            limits.record(&id, &raw, &response_headers, now);
            let usage = image_usage_from_headers(&response_headers, now).or_else(|| {
                lower.contains("usage_limit_reached").then(|| ImageUsage {
                    used_percent: 100.0,
                    reset_at: limits.accounts.get(&id).map(|q| q.resets_at),
                    window_minutes: window,
                    observed_at: now,
                })
            });
            if let Some(mut usage) = usage {
                if lower.contains("usage_limit_reached") {
                    usage.used_percent = 100.0;
                }
                limits.observe_usage(&id, usage, 0, &plan);
            }
            if let Err(error) = limits.save_to(&ImageLimits::path()) {
                eprintln!("[ImageQuota] 保存失败: {error}");
            }
            println!(
                "[ImageQuota] account={} path={} resets_at={:?}; text quota/current unchanged; upstream={}",
                id,
                path,
                limits.accounts.get(&id).map(|q| q.resets_at),
                String::from_utf8_lossy(&raw[..raw.len().min(300)])
            );
        }
        // Strict routes never rotate, but their known image limit still survives restart.
        // An unclassified short 429 is not grounds to sweep every account either.
        if hard.is_some() || !lower.contains("usage_limit_reached") {
            let mut builder = Response::builder()
                .status(429)
                .header("content-type", "application/json");
            if let Some(retry) = response_headers.get("retry-after") {
                builder = builder.header("retry-after", retry);
            }
            return builder.body(full_body(raw)).unwrap();
        }
    }
}

/// OpenAI 侧 Codex 生图后端整体的每分钟 token 上限（各号报同一个 organization，
/// "Rate limit reached for gpt-image-2-codex ... tokens per min (TPM) ... try again in 311ms"）。
/// 这是上游全局拥堵，不是本号限额：不封号、不冷却，等提示的几百毫秒后重试即可。
/// 返回建议等待的毫秒数（解析不到时给 500）。
fn org_tpm_retry_ms(lower: &str) -> Option<u64> {
    if !(lower.contains("rate limit reached") && lower.contains("tokens per min")) {
        return None;
    }
    let parsed = lower.split("try again in ").nth(1).and_then(|rest| {
        let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let value: f64 = num.parse().ok()?;
        let unit = &rest[num.len()..];
        Some(if unit.starts_with("ms") { value } else if unit.starts_with('s') { value * 1000.0 } else { value })
    });
    Some(parsed.map_or(500, |ms| ms.ceil().max(0.0) as u64))
}

/// 全局 TPM 拥堵时的等待：至少 200ms、至多 2s，加一点抖动，避免同一刻一起重试。
fn org_tpm_backoff(retry_ms: u64) -> std::time::Duration {
    let jitter = (uuid::Uuid::new_v4().as_u128() % 300) as u64;
    std::time::Duration::from_millis(retry_ms.clamp(200, 2000) + jitter)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedImageRequest {
    prompt: String,
    input_images: Vec<String>,
    size: Option<String>,
    quality: Option<String>,
    background: Option<String>,
    output_format: Option<String>,
}

fn push_image_value(out: &mut Vec<String>, val: &serde_json::Value) {
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        out.push(s.to_string());
    } else if let Some(obj) = val.as_object() {
        if let Some(url) = obj
            .get("image_url")
            .or_else(|| obj.get("url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(url.to_string());
        } else if let Some(b64) = obj
            .get("b64_json")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if b64.starts_with("data:") {
                out.push(b64.to_string());
            } else {
                out.push(format!("data:image/png;base64,{b64}"));
            }
        }
    } else if let Some(arr) = val.as_array() {
        for item in arr {
            push_image_value(out, item);
        }
    }
}

fn parse_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';').skip(1) {
        let trimmed = part.trim();
        if let Some(val) = trimmed
            .strip_prefix("boundary=")
            .or_else(|| trimmed.strip_prefix("BOUNDARY="))
        {
            let b = val.trim().trim_matches('"');
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
    }
    None
}

fn parse_multipart_image_request(body: &[u8], boundary: &str) -> Option<ParsedImageRequest> {
    use base64::Engine as _;
    let delim = format!("--{boundary}").into_bytes();
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let Some(rel) = body[pos..]
            .windows(delim.len())
            .position(|w| w == delim.as_slice())
        else {
            break;
        };
        let start = pos + rel + delim.len();
        if !parts.is_empty() {
            // Trim trailing \r\n before the next boundary
            let prev = parts.last_mut().unwrap();
            let end_idx = pos + rel;
            let slice_start = prev.as_ptr() as usize - body.as_ptr() as usize;
            let mut slice_end = end_idx;
            if slice_end >= slice_start + 2 && &body[slice_end - 2..slice_end] == b"\r\n" {
                slice_end -= 2;
            }
            *prev = &body[slice_start..slice_end];
        }
        if start + 2 <= body.len() && &body[start..start + 2] == b"--" {
            break;
        }
        let next_start = if start + 2 <= body.len() && &body[start..start + 2] == b"\r\n" {
            start + 2
        } else {
            start
        };
        parts.push(&body[next_start..]);
        pos = next_start;
    }

    let mut prompt = String::new();
    let mut input_images = Vec::new();
    let mut size = None;
    let mut quality = None;
    let mut background = None;
    let mut output_format = None;

    for part in parts {
        let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let hdr_str = String::from_utf8_lossy(&part[..hdr_end]);
        let content = &part[hdr_end + 4..];
        let mut field_name = None;
        let mut mime = None;
        for line in hdr_str.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-disposition:") {
                if let Some(idx) = line.find("name=\"") {
                    let rest = &line[idx + 6..];
                    if let Some(end) = rest.find('"') {
                        field_name = Some(rest[..end].to_string());
                    }
                }
            } else if lower.starts_with("content-type:") {
                if let Some((_, v)) = line.split_once(':') {
                    let ct = v.trim();
                    if !ct.is_empty() {
                        mime = Some(ct.to_string());
                    }
                }
            }
        }
        let Some(name) = field_name else { continue };
        match name.as_str() {
            "prompt" => prompt = String::from_utf8_lossy(content).trim().to_string(),
            "size" => size = Some(String::from_utf8_lossy(content).trim().to_string()).filter(|s| !s.is_empty()),
            "quality" => quality = Some(String::from_utf8_lossy(content).trim().to_string()).filter(|s| !s.is_empty()),
            "background" => background = Some(String::from_utf8_lossy(content).trim().to_string()).filter(|s| !s.is_empty()),
            "output_format" => output_format = Some(String::from_utf8_lossy(content).trim().to_string()).filter(|s| !s.is_empty()),
            "image" | "image[]" | "images" | "images[]" => {
                if !content.is_empty() {
                    let ct = mime.unwrap_or_else(|| "image/png".to_string());
                    let b64 = base64::engine::general_purpose::STANDARD.encode(content);
                    input_images.push(format!("data:{ct};base64,{b64}"));
                }
            }
            _ => {}
        }
    }
    if prompt.is_empty() {
        return None;
    }
    Some(ParsedImageRequest {
        prompt,
        input_images,
        size,
        quality,
        background,
        output_format,
    })
}

fn parse_image_request(headers: &hyper::HeaderMap, body: &Bytes) -> Option<ParsedImageRequest> {
    let ct = headers
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if ct.to_ascii_lowercase().contains("multipart/form-data") {
        let boundary = parse_multipart_boundary(ct)?;
        return parse_multipart_image_request(body, &boundary);
    }
    let val: serde_json::Value = serde_json::from_slice(body).ok()?;
    let prompt = val
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let mut input_images = Vec::new();
    if let Some(imgs) = val.get("images") {
        push_image_value(&mut input_images, imgs);
    }
    if let Some(img) = val.get("image") {
        push_image_value(&mut input_images, img);
    }
    let str_opt = |k: &str| {
        val.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Some(ParsedImageRequest {
        prompt,
        input_images,
        size: str_opt("size"),
        quality: str_opt("quality"),
        background: str_opt("background"),
        output_format: str_opt("output_format"),
    })
}

/// 文本额度兜底出图时驱动 image_generation 工具的文本模型。
/// 12-22 改用 gpt-6.3-astra：官方提示其用量是 gpt-6.2-astra 的 3 倍，实测看每 1% 周额度能多出多少张。
const RESPONSES_FALLBACK_MODEL: &str = "gpt-6.3-astra";

fn build_responses_image_payload(req: &ParsedImageRequest) -> serde_json::Value {
    let mut content = vec![serde_json::json!({
        "type": "input_text",
        "text": req.prompt,
    })];
    for url in &req.input_images {
        content.push(serde_json::json!({
            "type": "input_image",
            "image_url": url,
        }));
    }
    let mut tool = serde_json::Map::new();
    tool.insert("type".into(), serde_json::json!("image_generation"));
    if let Some(q) = req.quality.as_deref() {
        if matches!(q, "low" | "medium" | "high" | "auto") {
            tool.insert("quality".into(), serde_json::json!(q));
        }
    }
    if let Some(sz) = req.size.as_deref() {
        if matches!(sz, "1024x1024" | "1024x1536" | "1536x1024" | "auto") {
            tool.insert("size".into(), serde_json::json!(sz));
        }
    }
    if let Some(bg) = req.background.as_deref() {
        if matches!(bg, "transparent" | "opaque" | "auto") {
            tool.insert("background".into(), serde_json::json!(bg));
        }
    }
    if let Some(fmt) = req.output_format.as_deref() {
        if matches!(fmt, "png" | "jpeg" | "webp") {
            tool.insert("output_format".into(), serde_json::json!(fmt));
        }
    }
    serde_json::json!({
        "model": RESPONSES_FALLBACK_MODEL,
        "instructions": "You are an image generation assistant. Always call the image_generation tool to fulfill the user's image request faithfully. Never reply with text only.",
        "input": [{
            "role": "user",
            "content": content,
        }],
        "tools": [serde_json::Value::Object(tool)],
        "tool_choice": "auto",
        "stream": true,
        "store": false,
    })
}

fn extract_responses_image_b64(sse_bytes: &[u8]) -> Result<Vec<String>, String> {
    let text = String::from_utf8_lossy(sse_bytes);
    let mut images: Vec<String> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut last_error: Option<String> = None;

    for line in text.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        match obj.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "response.output_item.done" => {
                if let Some(item) = obj.get("item") {
                    if item.get("type").and_then(|v| v.as_str()) == Some("image_generation_call") {
                        let item_id = item
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if let Some(b64) = item
                            .get("result")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            if item_id.is_empty() || seen_ids.insert(item_id) {
                                images.push(b64.to_string());
                            }
                        }
                    }
                }
            }
            "response.completed" => {
                if let Some(items) = obj
                    .get("response")
                    .and_then(|r| r.get("output"))
                    .and_then(|o| o.as_array())
                {
                    for item in items {
                        if item.get("type").and_then(|v| v.as_str()) == Some("image_generation_call")
                        {
                            let item_id = item
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if let Some(b64) = item
                                .get("result")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                            {
                                if item_id.is_empty() || seen_ids.insert(item_id) {
                                    images.push(b64.to_string());
                                }
                            }
                        }
                    }
                }
            }
            "error" | "response.failed" => {
                // 保留上游整段 error（code、message、resets_*），日志里才看得出是哪种限额、多久恢复；
                // 调用方按其中的 rate_limit / resets 字段判断与冷却。
                last_error = Some(
                    obj.get("error")
                        .or_else(|| obj.get("response").and_then(|r| r.get("error")))
                        .filter(|e| !e.is_null())
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "responses_failed".into()),
                );
            }
            _ => {}
        }
    }
    if !images.is_empty() {
        Ok(images)
    } else {
        Err(last_error.unwrap_or_else(|| "no image_generation_call result in /responses".into()))
    }
}

/// Text-quota image fallback bookkeeping (in memory only): per-account in-flight count and
/// upstream 429 cooldown, so a rate-limited account is not hit again by every queued request.
#[derive(Default)]
struct TextFallbackState {
    in_flight: std::collections::HashMap<String, u32>,
    cooldown_until: std::collections::HashMap<String, i64>,
}

static TEXT_FALLBACK: std::sync::LazyLock<Mutex<TextFallbackState>> =
    std::sync::LazyLock::new(|| Mutex::new(TextFallbackState::default()));

/// How long a request waits for a free text-fallback slot before giving up with 429.
const TEXT_FALLBACK_SLOT_WAIT_SECS: u64 = 300;
const TEXT_FALLBACK_DEFAULT_COOLDOWN_SECS: i64 = 60;

struct TextFallbackSlot {
    id: String,
}

impl Drop for TextFallbackSlot {
    fn drop(&mut self) {
        if let Ok(mut st) = TEXT_FALLBACK.lock() {
            if let Some(n) = st.in_flight.get_mut(&self.id) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    st.in_flight.remove(&self.id);
                }
            }
        }
    }
}

/// Accounts opted into text-quota image fallback, with their concurrency cap.
/// Only accounts with `image_text_fallback_max_concurrency > 0` take part.
/// `parallel_only` keeps just the accounts that may share load while /images still has quota.
fn responses_fallback_candidates(
    store: &AccountStore,
    ids: &[String],
    parallel_only: bool,
) -> Vec<(String, u32)> {
    let mut ranked: Vec<(bool, i32, i32, String, u32)> = ids
        .iter()
        .filter_map(|id| {
            let acc = store.accounts.get(id)?;
            let cap = acc.image_text_fallback_max_concurrency.filter(|&v| v > 0)?;
            if parallel_only && !acc.image_text_fallback_parallel {
                return None;
            }
            if !acc.is_chatgpt_oauth() || acc.is_banned || acc.is_logged_out || acc.is_token_invalid
            {
                return None;
            }
            // Honour the account's own weekly reserve (保底); with none set, draw down to 0%.
            if acc.weekly_reserve_reached(chrono::Utc::now().timestamp()) {
                return None;
            }
            let (is_pro, wk_left, h5_left) = match acc.cached_quota.as_ref() {
                Some(q) => {
                    if q.five_hour_left <= 0.0 || q.weekly_left <= 0.0 {
                        return None;
                    }
                    (
                        q.plan_type.eq_ignore_ascii_case("pro"),
                        (q.weekly_left * 10.0).round() as i32,
                        (q.five_hour_left * 10.0).round() as i32,
                    )
                }
                None => (false, 500, 500),
            };
            Some((is_pro, wk_left, h5_left, id.clone(), cap))
        })
        .collect();
    // Prefer Pro first, then highest weekly remaining, then highest 5h remaining.
    ranked.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    ranked.into_iter().map(|x| (x.3, x.4)).collect()
}

/// Cooldown after an upstream 429 on /responses: retry-after, else the body's reset, else 60s.
fn text_fallback_cooldown_secs(headers: &reqwest::header::HeaderMap, body: &[u8], now: i64) -> i64 {
    let from_header = headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<i64>().ok());
    let from_body = serde_json::from_slice::<serde_json::Value>(body).ok().and_then(|v| {
        let e = v.get("error").cloned().unwrap_or(v);
        e.get("resets_in_seconds")
            .and_then(|x| x.as_i64())
            .or_else(|| e.get("resets_at").and_then(|x| x.as_i64()).map(|t| t - now))
    });
    from_header
        .or(from_body)
        .unwrap_or(TEXT_FALLBACK_DEFAULT_COOLDOWN_SECS)
        .clamp(30, 6 * 3600)
}

fn text_fallback_cool(id: &str, secs: i64, now: i64) {
    if let Ok(mut st) = TEXT_FALLBACK.lock() {
        st.cooldown_until.insert(id.to_string(), now + secs);
    }
}

enum SlotPick {
    Got(TextFallbackSlot),
    Full,
    None,
}

fn pick_text_fallback_slot(cands: &[(String, u32)], tried: &HashSet<String>, now: i64) -> SlotPick {
    let Ok(mut st) = TEXT_FALLBACK.lock() else {
        return SlotPick::None;
    };
    let mut any_full = false;
    for (id, cap) in cands {
        if tried.contains(id) || st.cooldown_until.get(id).is_some_and(|&t| t > now) {
            continue;
        }
        let n = st.in_flight.get(id).copied().unwrap_or(0);
        if n >= *cap {
            any_full = true;
            continue;
        }
        st.in_flight.insert(id.clone(), n + 1);
        return SlotPick::Got(TextFallbackSlot { id: id.clone() });
    }
    if any_full {
        SlotPick::Full
    } else {
        SlotPick::None
    }
}

/// Whether some opted-in account could take a text-fallback request right now (cooldowns only;
/// a full concurrency cap still counts as available because requests queue for a slot).
fn text_fallback_usable(cands: &[(String, u32)], now: i64) -> bool {
    let Ok(st) = TEXT_FALLBACK.lock() else {
        return false;
    };
    cands
        .iter()
        .any(|(id, _)| !st.cooldown_until.get(id).is_some_and(|&t| t > now))
}

/// `parallel`: called while /images still has quota. Only parallel-enabled accounts with a free
/// slot right now are used, nothing waits, and any failure returns None so the caller goes on
/// to the normal /images path. Otherwise (all /images exhausted) requests queue for a slot.
async fn try_responses_fallback(
    state: &ProxyState,
    path: &str,
    headers: &hyper::HeaderMap,
    body: &Bytes,
    ids: &[String],
    request_id: &str,
    parallel: bool,
) -> Option<Response<ProxyBody>> {
    let mut candidates = match state.store.lock() {
        Ok(store) => {
            if !store.settings.image_responses_fallback_enabled {
                return None;
            }
            responses_fallback_candidates(&store, ids, parallel)
        }
        Err(_) => return None,
    };
    if parallel {
        // Per account: its own image pool first, its text quota only once that pool is used up.
        let now = Utc::now().timestamp();
        match state.image_limits.lock() {
            Ok(limits) => candidates.retain(|(id, _)| limits.pool_exhausted(id, now)),
            Err(_) => return None,
        }
    }
    if candidates.is_empty() || !text_fallback_usable(&candidates, Utc::now().timestamp()) {
        return None;
    }
    if parallel {
        // Cheap pre-check so a saturated fallback never delays the /images path.
        let now = Utc::now().timestamp();
        let free = TEXT_FALLBACK.lock().ok().is_some_and(|st| {
            candidates.iter().any(|(id, cap)| {
                !st.cooldown_until.get(id).is_some_and(|&t| t > now)
                    && st.in_flight.get(id).copied().unwrap_or(0) < *cap
            })
        });
        if !free {
            return None;
        }
    }
    let Some(parsed) = parse_image_request(headers, body) else {
        if parallel {
            return None;
        }
        // Quota probes (e.g. an empty prompt) must not read "no quota" while the text-quota
        // fallback can still draw; answer a plain 400 so the caller goes on to a real request.
        return Some(
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header("content-type", "application/json")
                .body(full_body(Bytes::from(
                    serde_json::json!({"error": {
                        "type": "invalid_request_error", "code": "prompt_required",
                        "message": "[Codex Switcher] 生图独立池已用满，文本额度兜底可用；请求需要非空 prompt。",
                        "scope": "codex_images_text_fallback",
                    }})
                    .to_string(),
                )))
                .unwrap(),
        );
    };
    let payload = build_responses_image_payload(&parsed);
    let payload_bytes = Bytes::from(serde_json::to_vec(&payload).ok()?);
    let (resp_url, host) = get_upstream(true, None, "/responses");
    let mut resp_headers = headers_without_turn_state(&build_upstream_headers(headers, &host));
    resp_headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    resp_headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("text/event-stream"),
    );

    let mut tried: HashSet<String> = HashSet::new();
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(TEXT_FALLBACK_SLOT_WAIT_SECS);
    let mut waited = false;
    loop {
        let slot = match pick_text_fallback_slot(&candidates, &tried, Utc::now().timestamp()) {
            SlotPick::Got(slot) => slot,
            SlotPick::Full if !parallel && std::time::Instant::now() < deadline => {
                if !waited {
                    waited = true;
                    println!("[ImageQuota] /responses 兜底并发已满，排队等空位 request={}", request_id);
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            SlotPick::Full if parallel => return None,
            SlotPick::Full => {
                eprintln!(
                    "[ImageQuota] /responses 兜底等空位超过 {}s，放弃 request={}",
                    TEXT_FALLBACK_SLOT_WAIT_SECS, request_id
                );
                return None;
            }
            SlotPick::None => return None,
        };
        let id = slot.id.clone();
        tried.insert(id.clone());
        let Ok(access_token) = token(state, &id, false).await else {
            continue;
        };
        let mut template = history_template(state, request_id, &id, path, headers, body);
        template.source = "proxy_responses_fallback".into();
        let mut attempt = crate::image_history::Attempt::start(template);
        let response = match forward_with_token(
            state,
            &Method::POST,
            &resp_url,
            &resp_headers,
            &payload_bytes,
            &access_token,
        )
        .await
        {
            Ok(r) => r,
            Err(err) => {
                attempt.finish("unknown", None, 0, None, None);
                eprintln!("[ImageQuota] /responses 兜底 account={} 连接失败: {}", id, err);
                continue;
            }
        };
        let status = response.status();
        if !status.is_success() {
            let resp_headers_seen = response.headers().clone();
            let raw = response.bytes().await.unwrap_or_default();
            if status.as_u16() == 429 {
                if let Some(retry_ms) = org_tpm_retry_ms(&String::from_utf8_lossy(&raw).to_lowercase()) {
                    attempt.finish("capacity", Some(429), 0, None, None);
                    tokio::time::sleep(org_tpm_backoff(retry_ms)).await;
                    continue;
                }
                let now = Utc::now().timestamp();
                let secs = text_fallback_cooldown_secs(&resp_headers_seen, &raw, now);
                text_fallback_cool(&id, secs, now);
                attempt.finish("rate_limited", Some(429), 0, Some(now + secs), None);
                eprintln!(
                    "[ImageQuota] /responses 兜底 account={} 返回 429，冷却 {}s: {}",
                    id,
                    secs,
                    String::from_utf8_lossy(&raw[..raw.len().min(300)])
                );
            } else {
                attempt.finish("http_error", Some(status.as_u16()), 0, None, None);
                eprintln!(
                    "[ImageQuota] /responses 兜底 account={} 返回 HTTP {}: {}",
                    id,
                    status.as_u16(),
                    String::from_utf8_lossy(&raw[..raw.len().min(300)])
                );
            }
            continue;
        }
        let Ok(raw) = response.bytes().await else {
            attempt.finish("unknown", Some(status.as_u16()), 0, None, None);
            continue;
        };
        match extract_responses_image_b64(&raw) {
            Ok(images) => {
                let count = images.len();
                attempt.finish("success", Some(200), count as u64, None, None);
                let now = Utc::now().timestamp();
                if let Ok(mut limits) = state.image_limits.lock() {
                    limits.record_success(&id, count, now);
                    let _ = limits.save_to(&ImageLimits::path());
                }
                println!(
                    "[ImageQuota] account={} 通过 /responses 文本额度兜底成功出图 {} 张",
                    id, count
                );
                let data: Vec<serde_json::Value> = images
                    .into_iter()
                    .map(|b64| serde_json::json!({ "b64_json": b64 }))
                    .collect();
                let out = serde_json::json!({
                    "created": now,
                    "data": data,
                });
                return Some(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(full_body(Bytes::from(out.to_string())))
                        .unwrap(),
                );
            }
            Err(err) => {
                let lower = err.to_ascii_lowercase();
                if let Some(retry_ms) = org_tpm_retry_ms(&lower) {
                    // 上游全局拥堵：不冷却这个号，稍等后换下一个候选再试。
                    attempt.finish("capacity", Some(429), 0, None, None);
                    tokio::time::sleep(org_tpm_backoff(retry_ms)).await;
                    continue;
                }
                if lower.contains("rate_limit") || lower.contains("usage_limit") {
                    let now = Utc::now().timestamp();
                    let secs = text_fallback_cooldown_secs(
                        &reqwest::header::HeaderMap::new(),
                        err.as_bytes(),
                        now,
                    );
                    text_fallback_cool(&id, secs, now);
                    attempt.finish("rate_limited", Some(429), 0, Some(now + secs), None);
                    eprintln!("[ImageQuota] /responses 兜底 account={} 流内限额，冷却 {}s", id, secs);
                } else {
                    attempt.finish("http_error", Some(502), 0, None, None);
                }
                eprintln!(
                    "[ImageQuota] /responses 兜底 account={} 未产出图片: {}",
                    id, err
                );
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn org_tpm_limit_is_transient_not_an_account_limit() {
        let msg = "rate limit reached for gpt-image-2-codex (for limit gpt-image) in organization org-x on tokens per min (tpm): limit 300000000, used 300000000, requested 1774. please try again in 311ms. visit";
        assert_eq!(org_tpm_retry_ms(msg), Some(311));
        assert_eq!(org_tpm_retry_ms(&msg.replace("311ms", "1.5s")), Some(1500));
        assert_eq!(org_tpm_retry_ms("usage_limit_reached"), None);
        assert!(org_tpm_backoff(3) >= std::time::Duration::from_millis(200));
    }

    use super::*;

    #[test]
    fn text_fallback_only_uses_opted_in_accounts() {
        let mut store = AccountStore::default();
        let auth = serde_json::json!({"tokens": {"access_token": "eyJ.test"}});
        let on = store.add_account("on@example.com".into(), auth.clone(), None);
        let off = store.add_account("off@example.com".into(), auth, None);
        store.accounts.get_mut(&on.id).unwrap().image_text_fallback_max_concurrency = Some(2);
        let ids = vec![on.id.clone(), off.id.clone()];
        assert_eq!(responses_fallback_candidates(&store, &ids, false), vec![(on.id.clone(), 2)]);
        assert!(responses_fallback_candidates(&store, &ids, true).is_empty());
        store.accounts.get_mut(&on.id).unwrap().image_text_fallback_parallel = true;
        assert_eq!(responses_fallback_candidates(&store, &ids, true), vec![(on.id.clone(), 2)]);
    }

    #[test]
    fn text_fallback_uses_last_weekly_percent_unless_reserved() {
        let now = Utc::now().timestamp();
        let mut store = AccountStore::default();
        let auth = serde_json::json!({"tokens": {"access_token": "eyJ.test"}});
        let pro = store.add_account("pro@example.com".into(), auth, None);
        let acc = store.accounts.get_mut(&pro.id).unwrap();
        acc.image_text_fallback_max_concurrency = Some(10);
        acc.cached_quota = Some(crate::account::CachedQuota {
            desktop_gate: None,
            five_hour_left: 2.0,
            five_hour_reset: "".into(),
            five_hour_reset_at: Some(now + 300_000),
            primary_window_seconds: Some(604_800),
            five_hour_label: "周限额".into(),
            weekly_left: 100.0,
            weekly_reset: "".into(),
            weekly_reset_at: None,
            secondary_window_seconds: None,
            weekly_label: "周限额".into(),
            plan_type: "pro".into(),
            is_valid_for_cli: true,
            credits_balance: Some(0.0),
            has_credits: false,
            reset_credits: Some(0),
            spark: None,
            luna_reserve: None,
            updated_at: Utc::now(),
        });
        let ids = vec![pro.id.clone()];
        // 2% weekly left and no reserve: still used.
        assert_eq!(responses_fallback_candidates(&store, &ids, false), vec![(pro.id.clone(), 10)]);
        // A 5% reserve keeps the last 2% for the web.
        store.accounts.get_mut(&pro.id).unwrap().min_weekly_left_pct = Some(5);
        assert!(responses_fallback_candidates(&store, &ids, false).is_empty());
        // Fully used: dropped even without a reserve.
        let acc = store.accounts.get_mut(&pro.id).unwrap();
        acc.min_weekly_left_pct = None;
        acc.cached_quota.as_mut().unwrap().five_hour_left = 0.0;
        assert!(responses_fallback_candidates(&store, &ids, false).is_empty());
    }

    #[test]
    fn text_fallback_slots_respect_cap_and_cooldown() {
        let now = Utc::now().timestamp();
        let id = format!("slot-{}", uuid::Uuid::new_v4());
        let cands = vec![(id.clone(), 1)];
        let none = HashSet::new();
        let first = match pick_text_fallback_slot(&cands, &none, now) {
            SlotPick::Got(s) => s,
            _ => panic!("first slot"),
        };
        assert!(matches!(pick_text_fallback_slot(&cands, &none, now), SlotPick::Full));
        drop(first);
        assert!(matches!(pick_text_fallback_slot(&cands, &none, now), SlotPick::Got(_)));
        text_fallback_cool(&id, 60, now);
        assert!(!text_fallback_usable(&cands, now));
        assert!(matches!(pick_text_fallback_slot(&cands, &none, now), SlotPick::None));
        assert!(text_fallback_usable(&cands, now + 61));
    }

    #[test]
    fn pool_exhausted_counts_only_upstream_limits_until_reset() {
        let now = Utc::now().timestamp();
        let mut limits = ImageLimits::default();
        let body = serde_json::json!({"error":{"type":"usage_limit_reached","resets_at":now+3600,"limit_window_minutes":1440}});
        let headers = reqwest::header::HeaderMap::new();
        limits.record("a", body.to_string().as_bytes(), &headers, now);
        limits.record_proxy_cooldown("b", now, 120);
        assert!(limits.pool_exhausted("a", now));
        assert!(!limits.pool_exhausted("a", now + 3601));
        assert!(!limits.pool_exhausted("b", now));
        assert!(!limits.pool_exhausted("c", now));
    }

    #[test]
    fn text_fallback_cooldown_prefers_retry_after_then_body() {
        let now = 1_000_000;
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "120".parse().unwrap());
        assert_eq!(text_fallback_cooldown_secs(&h, b"{}", now), 120);
        let empty = reqwest::header::HeaderMap::new();
        let body = serde_json::json!({"error": {"resets_at": now + 900}}).to_string();
        assert_eq!(text_fallback_cooldown_secs(&empty, body.as_bytes(), now), 900);
        assert_eq!(text_fallback_cooldown_secs(&empty, b"x", now), 60);
    }

    #[test]
    fn image_paths_are_segment_scoped_and_keep_queries() {
        for path in [
            "/v1/images/edits",
            "/images/generations",
            "/codex/images/edits",
            "/backend-api/codex/images/edits?x=1",
        ] {
            assert!(is_image_path(path));
        }
        for path in ["/v1/responses", "/v1/images-other", "/v1/chat/completions"] {
            assert!(!is_image_path(path));
        }
        assert_eq!(upstream_path("/v1/images/edits?x=1"), "/images/edits?x=1");
        assert_eq!(
            get_upstream(true, None, upstream_path("/codex/images/edits")).0,
            "https://chatgpt.com/backend-api/codex/images/edits"
        );
    }

    #[test]
    fn image_limits_exclude_until_reset_and_never_fall_back_to_blocked_accounts() {
        let now = Utc::now().timestamp();
        let mut limits = ImageLimits::default();
        let body = serde_json::json!({"error":{"type":"usage_limit_reached", "resets_at":now+3600,"limit_window_minutes":1440}});
        let ids = vec!["a".into(), "b".into()];
        let headers = reqwest::header::HeaderMap::new();
        limits.record("a", body.to_string().as_bytes(), &headers, now);
        assert_eq!(
            select(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("b")
        );
        limits.record("b", body.to_string().as_bytes(), &headers, now);
        assert!(select(&limits, &ids, &HashSet::new(), now).is_none());
        assert_eq!(
            select(&limits, &ids, &HashSet::new(), now + 3600).as_deref(),
            Some("a")
        );
        assert!(select(&limits, &ids, &ids.iter().cloned().collect(), now + 3600).is_none());
    }

    #[test]
    fn retry_after_and_missing_reset_only_cool_images_briefly() {
        let now = Utc::now().timestamp();
        let mut limits = ImageLimits::default();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "120".parse().unwrap());
        limits.record("a", b"{}", &headers, now);
        limits.record("b", b"{}", &reqwest::header::HeaderMap::new(), now);
        assert_eq!(limits.blocked_until("a", now), Some(now + 120));
        assert_eq!(limits.blocked_until("b", now), Some(now + 60));
    }

    #[tokio::test]
    async fn image_exhaustion_reports_actual_earliest_reset() {
        let now = Utc::now().timestamp();
        let mut limits = ImageLimits::default();
        for (id, seconds) in [("a", 3600), ("b", 1200), ("unrelated", 10)] {
            limits.accounts.insert(
                id.into(),
                ImageLimit {
                    resets_at: now + seconds,
                    limit_window_minutes: Some(1440),
                },
            );
        }
        let response = exhausted(&limits, &["a".into(), "b".into()], now);
        assert_eq!(response.status(), 429);
        assert_eq!(response.headers()["retry-after"], "1200");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["scope"], "codex_images");
        assert_eq!(v["error"]["resets_at"], now + 1200);
    }

    #[test]
    fn persisted_limits_survive_restart_and_concurrent_stale_errors() {
        let now = Utc::now().timestamp();
        let dir = std::env::temp_dir().join(format!("image-limits-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image-limits.json");
        let mut limits = ImageLimits::default();
        let body = serde_json::json!({"error":{"resets_at":now+3600,"limit_window_minutes":1440}})
            .to_string();
        limits.record(
            "a",
            body.as_bytes(),
            &reqwest::header::HeaderMap::new(),
            now,
        );
        limits.record("a", b"{}", &reqwest::header::HeaderMap::new(), now);
        limits.save_to(&path).unwrap();
        let loaded = ImageLimits::load_from(&path);
        assert_eq!(loaded.blocked_until("a", now), Some(now + 3600));
        assert_eq!(loaded.accounts["a"].limit_window_minutes, Some(1440));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn routing_keeps_current_text_quota_and_strict_routes_unchanged() {
        let now = Utc::now().timestamp();
        let account = |id: &str, kind: &str, anchor: bool| {
            serde_json::json!({
                "id":id, "name":id, "auth_json":{"tokens":{"access_token":"eyJ.test"}},
                "created_at":Utc::now(), "kind":kind, "is_session_anchor":anchor,
                "cached_quota":{
                    "five_hour_left":0.0, "five_hour_reset":"later", "five_hour_reset_at":now+9999,
                    "weekly_left":0.0, "weekly_reset":"later", "weekly_reset_at":now+99999,
                    "plan_type":"team", "updated_at":Utc::now()
                }
            })
        };
        let store: AccountStore = serde_json::from_value(serde_json::json!({
            "accounts":{"a":account("a","chatgpt_oauth",false),
                "b":account("b","chatgpt_oauth",false),
                "anchor":account("anchor","chatgpt_oauth",true),
                "relay":account("relay","relay",false)},
            "current":"a", "version":1
        }))
        .unwrap();
        let before = serde_json::to_value(&store).unwrap();
        let ids = candidates(&store, None);
        assert_eq!(ids, ["a", "anchor", "b"]);
        let mut limits = ImageLimits::default();
        limits.record("a", b"{}", &reqwest::header::HeaderMap::new(), now);
        assert_eq!(
            select(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("anchor")
        );
        assert_eq!(candidates(&store, Some("a")), ["a"]);
        assert!(select(
            &limits,
            &candidates(&store, Some("a")),
            &HashSet::new(),
            now
        )
        .is_none());
        assert!(candidates(&store, Some("relay")).is_empty());
        assert_eq!(
            serde_json::to_value(&store).unwrap(),
            before,
            "image routing must not change current, text quota, or OAuth identity"
        );
        let mut store = store;
        store
            .accounts
            .get_mut("a")
            .unwrap()
            .image_auto_switch_enabled = false;
        store
            .accounts
            .get_mut("b")
            .unwrap()
            .text_auto_switch_enabled = false;
        assert!(!candidates(&store, None).contains(&"a".to_string()));
        assert!(candidates(&store, None).contains(&"b".to_string()));
        assert_eq!(candidates(&store, Some("a")), ["a"]); // explicit hard route
    }

    fn image_headers(limit: &str, used: &str, reset_at: i64) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("x-codex-active-limit", limit.parse().unwrap());
        h.insert("x-codex-primary-used-percent", used.parse().unwrap());
        h.insert("x-codex-primary-reset-at", reset_at.to_string().parse().unwrap());
        h.insert("x-codex-primary-window-minutes", "1440".parse().unwrap());
        h
    }

    #[test]
    fn only_imagegen_headers_are_recorded_as_image_usage() {
        let now = 1_000_000;
        let usage = image_usage_from_headers(&image_headers("imagegen_premium", "48", now + 600), now).unwrap();
        assert_eq!(usage.used_percent, 48.0);
        assert_eq!(usage.reset_at, Some(now + 600));
        assert_eq!(usage.window_minutes, Some(1440));
        assert!(image_usage_from_headers(&image_headers("codex", "48", now), now).is_none());
        assert!(image_usage_from_headers(&reqwest::header::HeaderMap::new(), now).is_none());
    }

    #[test]
    fn estimate_needs_a_clear_rise_and_counts_remaining_images() {
        let now = 1_000_000;
        let reset = now + 80_000;
        let mut limits = ImageLimits::default();
        let obs = |used: f64, at: i64| ImageUsage { used_percent: used, reset_at: Some(reset), window_minutes: Some(1440), observed_at: at };
        // Lagging header: several images without a visible rise give no estimate.
        for i in 0..5 { limits.observe_usage("a", obs(48.0, now + i), 1, "pro"); }
        assert!(limits.images_per_percent("pro").is_none());
        assert!(limits.snapshot(now + 10)["accounts"]["a"].get("estimated_remaining_images").is_none());
        assert_eq!(limits.snapshot(now + 10)["accounts"]["a"]["used_percent"], 48.0);
        // 20 more images moved the counter 48 -> 58: 2.4 images per percent (incl. the 5 lagged).
        for i in 0..20 { limits.observe_usage("a", obs(if i == 19 { 58.0 } else { 48.0 }, now + 10 + i), 1, "pro"); }
        let rate = limits.images_per_percent("pro").unwrap();
        assert!((rate - 2.4).abs() < 1e-9, "{rate}");
        let snap = limits.snapshot(now + 100);
        assert_eq!(snap["accounts"]["a"]["estimated_window_images"], 240);
        assert_eq!(snap["accounts"]["a"]["estimated_remaining_images"], 100);
        // Other plans do not borrow this rate; a passed reset shows a refilled window.
        assert!(limits.images_per_percent("plus").is_none());
        let after = limits.snapshot(reset + 1);
        assert_eq!(after["accounts"]["a"]["used_percent"], 0.0);
        assert_eq!(after["accounts"]["a"]["usage_fresh"], false);
    }

    #[test]
    fn new_window_restarts_image_counting() {
        let now = 1_000_000;
        let mut limits = ImageLimits::default();
        let obs = |used: f64, reset: i64| ImageUsage { used_percent: used, reset_at: Some(reset), window_minutes: None, observed_at: now };
        limits.observe_usage("a", obs(90.0, now + 100), 3, "plus");
        limits.observe_usage("a", obs(1.0, now + 90_000), 2, "plus");
        assert_eq!(limits.samples["a"].last().unwrap().images, 2);
        assert!(limits.images_per_percent("plus").is_none());
    }

    #[test]
    fn successful_image_counts_are_outputs_not_requests_and_roll_over_24h() {
        let now = Utc::now().timestamp();
        assert_eq!(output_image_count(br#"{"data":[{"b64_json":"abc"},{"url":"https://example.com/image"},{"b64_json":""},{}]}"#), 2);
        assert_eq!(output_image_count(br#"{"error":{"message":"failed"}}"#), 0);
        let mut limits = ImageLimits::default();
        limits.accounts.insert(
            "a".into(),
            ImageLimit {
                resets_at: now + 100,
                limit_window_minutes: Some(1440),
            },
        );
        limits.record_success("a", 2, now - 86401);
        limits.record_success("a", 3, now);
        assert_eq!(limits.blocked_until("a", now), Some(now + 100));
        assert_eq!(limits.snapshot(now)["accounts"]["a"]["generated_24h"], 3);
        limits.record_success("a", 1, now + 101);
        assert!(limits.blocked_until("a", now + 101).is_none());
        assert_eq!(
            limits.snapshot(now + 101)["accounts"]["a"]["generated_24h"],
            4
        );
        assert_eq!(
            limits.snapshot(now + 86502)["accounts"]["a"]["generated_24h"],
            0
        );
    }

    #[test]
    fn select_balances_by_used_percent_then_24h_count_and_dispatch_order() {
        let now = 1_000_000;
        let mut limits = ImageLimits::default();
        let ids: Vec<String> = vec!["a".into(), "b".into(), "c".into(), "anchor".into()];

        // 1) All unused: concurrent dispatches spread round-robin across all accounts including anchor.
        let mut first_wave = Vec::new();
        for _ in 0..4 {
            let picked = select_balanced(&limits, &ids, &HashSet::new(), now).unwrap();
            limits.mark_dispatched(&picked);
            first_wave.push(picked);
        }
        assert_eq!(first_wave, vec!["a", "b", "c", "anchor"]);

        // 2) Lower fresh used_percent wins over lower id.
        let obs = |used: f64, reset: i64| ImageUsage {
            used_percent: used,
            reset_at: Some(reset),
            window_minutes: Some(1440),
            observed_at: now,
        };
        limits.observe_usage("a", obs(20.0, now + 3600), 10, "team");
        limits.observe_usage("b", obs(5.0, now + 3600), 5, "team");
        limits.observe_usage("c", obs(12.0, now + 3600), 8, "team");
        limits.observe_usage("anchor", obs(15.0, now + 3600), 6, "team");
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("b")
        );

        // 3) Same used_percent: fewer 24h confirmed images wins (handles lagging headers).
        limits.observe_usage("b", obs(12.0, now + 3600), 0, "team");
        limits.record_success("b", 10, now);
        limits.record_success("c", 3, now);
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("c")
        );

        // 4) Expired usage window resets effective used_percent to 0% (among non-expiring
        //    windows, lowest used_percent wins immediately).
        let obs_5h = |used: f64, reset: i64| ImageUsage {
            used_percent: used,
            reset_at: Some(reset),
            window_minutes: Some(300),
            observed_at: now,
        };
        limits.observe_usage("a", obs_5h(80.0, now - 10), 0, "team");
        limits.observe_usage("b", obs_5h(12.0, now + 10_800), 0, "team");
        limits.observe_usage("c", obs_5h(12.0, now + 10_800), 0, "team");
        limits.observe_usage("anchor", obs_5h(15.0, now + 10_800), 0, "team");
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn select_shares_all_pools_and_prioritizes_expiring_soon_windows() {
        let now = 2_000_000;
        let mut limits = ImageLimits::default();
        let ids: Vec<String> = vec![
            "shared_5h".into(),
            "ded_later".into(),
            "ded_soon".into(),
            "ded_fresh".into(),
        ];
        // 5h shared pool expiring in 30m (within 2h) -> gets expiring-soon priority!
        limits.observe_usage(
            "shared_5h",
            ImageUsage {
                used_percent: 20.0,
                reset_at: Some(now + 1800),
                window_minutes: Some(300),
                observed_at: now,
            },
            40,
            "team",
        );
        // 24h dedicated expiring later (10h) with low usage (10%).
        limits.observe_usage(
            "ded_later",
            ImageUsage {
                used_percent: 10.0,
                reset_at: Some(now + 36_000),
                window_minutes: Some(1440),
                observed_at: now,
            },
            20,
            "team",
        );
        // 24h dedicated expiring soonest (10m) with high usage (85%) -> MUST go first!
        limits.observe_usage(
            "ded_soon",
            ImageUsage {
                used_percent: 85.0,
                reset_at: Some(now + 600),
                window_minutes: Some(1440),
                observed_at: now,
            },
            1500,
            "pro",
        );
        // 24h dedicated already reset (no active expiry yet) -> 0% fresh usage.
        limits.observe_usage(
            "ded_fresh",
            ImageUsage {
                used_percent: 90.0,
                reset_at: Some(now - 10),
                window_minutes: Some(1440),
                observed_at: now - 3600,
            },
            0,
            "team",
        );

        // 1) Expiring soonest (10m) goes first.
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("ded_soon")
        );
        // 2) Next expiring soon (5h shared expiring in 30m) goes second so its 5h window isn't wasted.
        let mut tried = HashSet::from(["ded_soon".to_string()]);
        assert_eq!(
            select_balanced(&limits, &ids, &tried, now).as_deref(),
            Some("shared_5h")
        );
        // 3) Among non-expiring accounts, 0% fresh beats 10% used.
        tried.insert("shared_5h".into());
        assert_eq!(
            select_balanced(&limits, &ids, &tried, now).as_deref(),
            Some("ded_fresh")
        );
        tried.insert("ded_fresh".into());
        assert_eq!(
            select_balanced(&limits, &ids, &tried, now).as_deref(),
            Some("ded_later")
        );

        // 4) Non-expiring accounts spread evenly across all pools by relative concurrency load,
        //    and Pro (soft cap 5) gets a second slot before Team (soft cap 3).
        let mut normal = ImageLimits::default();
        let pair: Vec<String> = vec!["pro_old".into(), "team_5h".into()];
        normal.observe_usage(
            "pro_old",
            ImageUsage {
                used_percent: 83.0,
                reset_at: Some(now + 50_000),
                window_minutes: Some(1440),
                observed_at: now,
            },
            900,
            "pro",
        );
        normal.observe_usage(
            "team_5h",
            ImageUsage {
                used_percent: 0.0,
                reset_at: Some(now + 14_000),
                window_minutes: Some(300),
                observed_at: now,
            },
            0,
            "team",
        );
        // At 0 in-flight, idle fresher 5h Team is picked ahead of 83% old Pro.
        assert_eq!(
            select_balanced(&normal, &pair, &HashSet::new(), now).as_deref(),
            Some("team_5h")
        );
        // Once team_5h has 1 in-flight, idle pro_old (0 in-flight) gets the next request.
        normal.in_flight.insert("team_5h".into(), 1);
        assert_eq!(
            select_balanced(&normal, &pair, &HashSet::new(), now).as_deref(),
            Some("pro_old")
        );
        // Once both have 1 in-flight, Pro (1/5 = 200) beats Team (1/3 = 333) for the 3rd request.
        normal.in_flight.insert("pro_old".into(), 1);
        assert_eq!(
            select_balanced(&normal, &pair, &HashSet::new(), now).as_deref(),
            Some("pro_old")
        );
    }

    #[test]
    fn select_burns_high_priority_accounts_first_and_spills_when_saturated() {
        let now = 2_000_000;
        let mut limits = ImageLimits::default();
        let ids: Vec<String> = vec!["backup".into(), "pro_expiring".into(), "plus_burn".into()];
        let priorities = BTreeMap::from([
            ("backup".to_string(), -10),
            ("pro_expiring".to_string(), 0),
            ("plus_burn".to_string(), 10),
        ]);
        // Even if Pro is expiring within 30m, a +10 burn-first Plus goes first!
        limits.observe_usage(
            "pro_expiring",
            ImageUsage {
                used_percent: 10.0,
                reset_at: Some(now + 1800),
                window_minutes: Some(1440),
                observed_at: now,
            },
            20,
            "pro",
        );
        limits.observe_usage(
            "plus_burn",
            ImageUsage {
                used_percent: 40.0,
                reset_at: Some(now + 60_000),
                window_minutes: Some(1440),
                observed_at: now,
            },
            80,
            "plus",
        );
        assert_eq!(
            select_balanced_with_priorities(&limits, &ids, &priorities, &HashSet::new(), now)
                .as_deref(),
            Some("plus_burn")
        );
        // Up to PRO_SOFT_CONCURRENCY (5) concurrent requests keep draining plus_burn.
        limits.in_flight.insert("plus_burn".into(), PRO_SOFT_CONCURRENCY - 1);
        assert_eq!(
            select_balanced_with_priorities(&limits, &ids, &priorities, &HashSet::new(), now)
                .as_deref(),
            Some("plus_burn")
        );
        // Once saturated (5 in-flight), burst spills over to normal (0) before backup (-10).
        limits.in_flight.insert("plus_burn".into(), PRO_SOFT_CONCURRENCY);
        assert_eq!(
            select_balanced_with_priorities(&limits, &ids, &priorities, &HashSet::new(), now)
                .as_deref(),
            Some("pro_expiring")
        );
        // Backup (-10) is only used after both +10 and 0 are tried.
        let tried = HashSet::from(["plus_burn".to_string(), "pro_expiring".to_string()]);
        assert_eq!(
            select_balanced_with_priorities(&limits, &ids, &priorities, &tried, now).as_deref(),
            Some("backup")
        );
    }

    #[test]
    fn proxy_connect_failure_cools_down_account_and_skips_it() {
        assert!(is_pre_send_connect_failure("转发请求失败: error sending request ... tls handshake eof"));
        assert!(is_pre_send_connect_failure("socks5 127.0.0.1:40001 connect failed"));
        assert!(is_pre_send_connect_failure("账号绑定的出口节点 foo 不在本地节点表（fail-closed）"));
        assert!(!is_pre_send_connect_failure("unexpected eof while reading response body"));

        let mut limits = ImageLimits::default();
        let ids: Vec<String> = ["bad".into(), "good".into()].into();
        let now = 2_000_000;
        limits.record_proxy_cooldown("bad", now, 300);
        assert_eq!(limits.blocked_until("bad", now), Some(now + 300));
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now).as_deref(),
            Some("good")
        );
        // After cooldown expires, failed account still ranks behind healthy ones until it recovers.
        assert_eq!(limits.blocked_until("bad", now + 301), None);
        limits.record_success("good", 50, now);
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now + 301).as_deref(),
            Some("good")
        );
        // Once bad succeeds, its failure penalty clears.
        limits.record_success("bad", 1, now + 302);
        assert_eq!(
            select_balanced(&limits, &ids, &HashSet::new(), now + 303).as_deref(),
            Some("bad")
        );
    }

    #[test]
    fn node_failures_expire_and_are_dropped_when_the_node_changes() {
        let mut limits = ImageLimits::default();
        let ids: Vec<String> = vec!["a".into(), "b".into()];
        let now = 1_000_000;
        // "b" has generated more, so a healthy "a" is preferred.
        limits.record_success("b", 5, now);
        let pick = |l: &ImageLimits, t| select(l, &ids, &HashSet::new(), t).unwrap();
        assert_eq!(pick(&limits, now), "a");

        limits.record_proxy_cooldown("a", now, PROXY_CONNECT_COOLDOWN_SECS);
        assert_eq!(pick(&limits, now + 1), "b");
        assert_eq!(pick(&limits, now + PROXY_CONNECT_COOLDOWN_SECS + 1), "b");
        assert_eq!(pick(&limits, now + 2 * PROXY_CONNECT_COOLDOWN_SECS + 1), "a");

        limits.clear_node_failures("a");
        assert_eq!(pick(&limits, now + 1), "a");
    }

    #[test]
    fn candidates_exclude_free_accounts_from_image_rotation() {
        let mut store = AccountStore::default();
        store.settings.allow_auto_switch_to_free = true;
        let auth = serde_json::json!({"tokens": {"access_token": "eyJ.test"}});
        let free_on = store.add_account("free-on@example.com".into(), auth.clone(), None);
        let team_on = store.add_account("team-on@example.com".into(), auth, None);
        store.current = Some(free_on.id.clone());
        for (id, plan) in [(&free_on.id, "free"), (&team_on.id, "team")] {
            let acc = store.accounts.get_mut(id).unwrap();
            acc.image_auto_switch_enabled = true;
            acc.cached_quota = Some(serde_json::from_value(serde_json::json!({
                "five_hour_left": 100.0, "five_hour_reset": "later", "five_hour_reset_at": Utc::now().timestamp() + 9999,
                "weekly_left": 100.0, "weekly_reset": "later", "weekly_reset_at": Utc::now().timestamp() + 99999,
                "plan_type": plan, "updated_at": Utc::now()
            })).unwrap());
        }
        let ids = candidates(&store, None);
        assert_eq!(ids, vec![team_on.id]);
    }

    #[test]
    fn shared_5h_pool_uses_previous_5h_success_count_not_plan_estimate() {
        let mut limits = ImageLimits::default();
        let now = 2_000_000;
        let reset_at = now + 3 * 3600; // current 5h window: [now - 2h, now + 3h)
        // Record a 24h dedicated team account with 200 images/window to ensure it doesn't leak into 5h shared.
        limits.observe_usage(
            "ded",
            ImageUsage {
                used_percent: 0.0,
                reset_at: Some(now + 86400),
                window_minutes: Some(1440),
                observed_at: now - 100,
            },
            0,
            "team",
        );
        limits.observe_usage(
            "ded",
            ImageUsage {
                used_percent: 50.0,
                reset_at: Some(now + 86400),
                window_minutes: Some(1440),
                observed_at: now - 10,
            },
            100,
            "team",
        );
        // Record a 5h shared team account with 260 images in the previous 5h window [now - 7h, now - 2h).
        limits.observe_usage(
            "sh5",
            ImageUsage {
                used_percent: 25.0,
                reset_at: Some(reset_at),
                window_minutes: Some(300),
                observed_at: now - 10,
            },
            0,
            "team",
        );
        limits.record_success("sh5", 260, now - 4 * 3600);
        limits.record_success("sh5", 10, now - 60);

        let snap = limits.snapshot(now);
        let sh5 = &snap["accounts"]["sh5"];
        assert_eq!(sh5["estimated_window_images"], 260);
        assert_eq!(sh5["estimated_remaining_images"], 195); // 260 * 75%
        assert_eq!(sh5["generated_5h"], 10);
        assert!(sh5["generated_today"].as_u64().unwrap() >= 10);
    }

    #[test]
    fn responses_fallback_parses_json_multipart_and_extracts_sse_images() {
        // 1) JSON /edits request with images array
        let mut h = hyper::HeaderMap::new();
        h.insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("application/json"),
        );
        let body = Bytes::from(
            serde_json::json!({
                "model": "gpt-image-2.5-sunburst",
                "prompt": "add sunglasses",
                "quality": "high",
                "size": "1024x1024",
                "images": [{"image_url": "data:image/png;base64,AAAA"}]
            })
            .to_string(),
        );
        let parsed = parse_image_request(&h, &body).unwrap();
        assert_eq!(parsed.prompt, "add sunglasses");
        assert_eq!(parsed.input_images, vec!["data:image/png;base64,AAAA"]);
        let payload = build_responses_image_payload(&parsed);
        assert_eq!(payload["tools"][0]["type"], "image_generation");
        assert_eq!(payload["tools"][0]["quality"], "high");
        assert_eq!(payload["input"][0]["content"][1]["type"], "input_image");

        // 2) Multipart /edits request
        let mut mh = hyper::HeaderMap::new();
        mh.insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("multipart/form-data; boundary=BOUND123"),
        );
        let mbody = Bytes::from(
            "--BOUND123\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmake it blue\r\n--BOUND123\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNGDATA\r\n--BOUND123--\r\n",
        );
        let mparsed = parse_image_request(&mh, &mbody).unwrap();
        assert_eq!(mparsed.prompt, "make it blue");
        assert_eq!(mparsed.input_images.len(), 1);
        assert!(mparsed.input_images[0].starts_with("data:image/png;base64,"));

        // 3) SSE extraction
        let sse = b"event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"ig_1\",\"type\":\"image_generation_call\",\"status\":\"completed\",\"result\":\"iVBORw0KGgo=\"}}\n\n";
        let extracted = extract_responses_image_b64(sse).unwrap();
        assert_eq!(extracted, vec!["iVBORw0KGgo="]);
    }

    #[test]
    fn hard_concurrency_cap_prevents_overloading_account() {
        let mut limits = ImageLimits::default();
        let ids = vec!["ph_pro".to_string(), "team_a".to_string()];
        let priorities = BTreeMap::new();
        let mut caps = BTreeMap::new();
        caps.insert("ph_pro".to_string(), Some(2));
        caps.insert("team_a".to_string(), None);
        let tried = HashSet::new();

        // At 1 in-flight, ph_pro is still below its cap of 2.
        limits.in_flight.insert("ph_pro".into(), 1);
        limits.in_flight.insert("team_a".into(), 2);
        assert_eq!(
            select_balanced_with_limits(&limits, &ids, &priorities, &caps, &tried, 1000).as_deref(),
            Some("ph_pro")
        );

        // At 2 in-flight, ph_pro hits its hard cap of 2 and MUST NOT be selected even if team_a is busy.
        limits.in_flight.insert("ph_pro".into(), 2);
        limits.in_flight.insert("team_a".into(), 5);
        assert_eq!(
            select_balanced_with_limits(&limits, &ids, &priorities, &caps, &tried, 1000).as_deref(),
            Some("team_a")
        );

        // If ph_pro is the only candidate and already at cap, returns None (triggers wait loop).
        assert_eq!(
            select_balanced_with_limits(
                &limits,
                &["ph_pro".to_string()],
                &priorities,
                &caps,
                &tried,
                1000
            ),
            None
        );
    }

    #[test]
    fn weekly_reserve_stops_both_dual_window_and_weekly_only_pro() {
        let now = Utc::now().timestamp();
        let make = |id: &str| -> crate::account::Account {
            serde_json::from_value(serde_json::json!({
                "id": id,
                "name": id,
                "kind": "chatgpt_oauth",
                "created_at": "2026-01-01T00:00:00Z",
                "auth_json": {"tokens": {"access_token": "tok"}},
                "image_auto_switch_enabled": true,
                "min_weekly_left_pct": 10
            }))
            .unwrap()
        };
        let mut store = AccountStore::default();

        // 1) Dual-window Team with weekly_left=10% and min_weekly_left_pct=10 -> excluded
        let mut team = make("team_1");
        team.cached_quota = Some(crate::account::CachedQuota {
            desktop_gate: None,
            five_hour_left: 100.0,
            five_hour_reset: "".into(),
            five_hour_reset_at: Some(now + 10_000),
            primary_window_seconds: Some(18_000),
            five_hour_label: "5H 限额".into(),
            weekly_left: 10.0,
            weekly_reset: "".into(),
            weekly_reset_at: Some(now + 100_000),
            secondary_window_seconds: Some(604_800),
            weekly_label: "周限额".into(),
            plan_type: "team".into(),
            is_valid_for_cli: true,
            credits_balance: Some(0.0),
            has_credits: false,
            reset_credits: Some(0),
            spark: None,
            luna_reserve: None,
            updated_at: Utc::now(),
        });

        // 2) Weekly-only Pro with five_hour_left=9% (label 周限额) and min_weekly_left_pct=10 -> excluded
        let mut pro = make("pro_1");
        pro.cached_quota = Some(crate::account::CachedQuota {
            desktop_gate: None,
            five_hour_left: 9.0,
            five_hour_reset: "".into(),
            five_hour_reset_at: Some(now + 100_000),
            primary_window_seconds: Some(604_800),
            five_hour_label: "周限额".into(),
            weekly_left: 100.0,
            weekly_reset: "".into(),
            weekly_reset_at: None,
            secondary_window_seconds: None,
            weekly_label: "周限额".into(),
            plan_type: "pro".into(),
            is_valid_for_cli: true,
            credits_balance: Some(0.0),
            has_credits: false,
            reset_credits: Some(0),
            spark: None,
            luna_reserve: None,
            updated_at: Utc::now(),
        });

        // 3) Healthy account above reserve (15% > 10%) -> included
        let mut ok_acc = pro.clone();
        ok_acc.id = "pro_ok".into();
        ok_acc.cached_quota.as_mut().unwrap().five_hour_left = 15.0;

        // 4) Expired weekly window (reset_at <= now) with stale 0% -> auto-resumes!
        let mut reset_acc = team.clone();
        reset_acc.id = "team_reset".into();
        reset_acc.cached_quota.as_mut().unwrap().weekly_left = 0.0;
        reset_acc.cached_quota.as_mut().unwrap().weekly_reset_at = Some(now - 10);

        store.accounts.insert(team.id.clone(), team);
        store.accounts.insert(pro.id.clone(), pro);
        store.accounts.insert(ok_acc.id.clone(), ok_acc);
        store.accounts.insert(reset_acc.id.clone(), reset_acc);

        let got = candidates(&store, None);
        assert_eq!(got, vec!["pro_ok".to_string(), "team_reset".to_string()]);
    }

    #[test]
    fn weekly_headers_update_the_window_the_reserve_reads() {
        let now = Utc::now().timestamp();
        let headers = |pairs: &[(&'static str, String)]| {
            let mut h = reqwest::header::HeaderMap::new();
            for (k, v) in pairs {
                h.insert(*k, v.parse().unwrap());
            }
            h
        };
        let account = |five_left: f64, five_secs: i64, weekly_reset_at: Option<i64>| {
            serde_json::from_value::<crate::account::Account>(serde_json::json!({
                "id": "a", "name": "a", "kind": "chatgpt_oauth",
                "created_at": "2026-01-01T00:00:00Z",
                "auth_json": {"tokens": {"access_token": "tok"}},
                "image_auto_switch_enabled": true,
                "min_weekly_left_pct": 10,
                "cached_quota": {
                    "five_hour_left": five_left, "five_hour_reset": "",
                    "five_hour_reset_at": now + 1_000, "primary_window_seconds": five_secs,
                    "five_hour_label": if five_secs > 86_400 { "周限额" } else { "5H 限额" },
                    "weekly_left": 100.0, "weekly_reset": "", "weekly_reset_at": weekly_reset_at,
                    "weekly_label": "周限额", "plan_type": "pro", "is_valid_for_cli": true,
                    "updated_at": "2026-01-01T00:00:00Z"
                }
            }))
            .unwrap()
        };

        // Weekly-only Pro, as sent by upstream: the secondary window is an empty placeholder.
        let pro_headers = headers(&[
            ("x-codex-active-limit", "premium".into()),
            ("x-codex-primary-used-percent", "90".into()),
            ("x-codex-primary-window-minutes", "10080".into()),
            ("x-codex-primary-reset-at", (now + 5_000).to_string()),
            ("x-codex-secondary-used-percent", "0".into()),
            ("x-codex-secondary-window-minutes", "0".into()),
            ("x-codex-secondary-reset-at", "".into()),
        ]);
        let mut pro = account(80.0, 604_800, None);
        assert!(!pro.weekly_reserve_reached(now));
        let usage = weekly_usage_from_headers(&pro_headers, now).unwrap();
        usage.apply_to(pro.cached_quota.as_mut().unwrap());
        let q = pro.cached_quota.as_ref().unwrap();
        assert_eq!((q.five_hour_left, q.five_hour_reset_at), (10.0, Some(now + 5_000)));
        assert_eq!((q.weekly_left, q.weekly_reset_at), (100.0, None));
        assert!(pro.weekly_reserve_reached(now));

        // Dual-window account: weekly is the secondary window; the 5h window is untouched.
        let mut team = account(70.0, 18_000, Some(now + 9_000));
        let team_headers = headers(&[
            ("x-codex-primary-used-percent", "30".into()),
            ("x-codex-primary-window-minutes", "300".into()),
            ("x-codex-secondary-used-percent", "95".into()),
            ("x-codex-secondary-window-minutes", "10080".into()),
        ]);
        let usage = weekly_usage_from_headers(&team_headers, now).unwrap();
        usage.apply_to(team.cached_quota.as_mut().unwrap());
        let q = team.cached_quota.as_ref().unwrap();
        assert_eq!((q.five_hour_left, q.weekly_left), (70.0, 5.0));
        assert!(team.weekly_reserve_reached(now));

        // The dedicated 24h image pool says nothing about the weekly allowance.
        assert_eq!(weekly_usage_from_headers(&image_headers("imagegen_premium", "99", now), now), None);
    }

    #[test]
    fn reconcile_quota_resets_clears_stale_weekly_block_but_keeps_24h_imagegen_block() {
        let now = 1_797_650_000;
        let mut limits = ImageLimits::default();
        // 1) Pro weekly block from before reset card (resets Dec 24, 10080 min window)
        limits.accounts.insert(
            "pro_reset".into(),
            ImageLimit {
                resets_at: now + 5 * 86400,
                limit_window_minutes: Some(10080),
            },
        );
        limits.usage.insert(
            "pro_reset".into(),
            ImageUsage {
                used_percent: 100.0,
                reset_at: Some(now + 5 * 86400),
                window_minutes: Some(10080),
                observed_at: now - 600,
            },
        );
        // 2) Team dedicated 24h imagegen block (1440 min window)
        limits.accounts.insert(
            "team_24h".into(),
            ImageLimit {
                resets_at: now + 86400,
                limit_window_minutes: Some(1440),
            },
        );

        let mut hints = BTreeMap::new();
        // Pro reset card redeemed -> weekly_left=100%, reset_at moved forward to +7 days
        hints.insert(
            "pro_reset".into(),
            QuotaResetHint {
                weekly_reset_at: Some(now + 7 * 86400),
                weekly_left: 100.0,
                updated_at: now - 60,
                is_weekly_only_pro: true,
            },
        );
        // Team text weekly quota is 100% with weekly_reset_at > 24h block — MUST NOT clear 24h imagegen block!
        hints.insert(
            "team_24h".into(),
            QuotaResetHint {
                weekly_reset_at: Some(now + 4 * 86400),
                weekly_left: 100.0,
                updated_at: now - 10,
                is_weekly_only_pro: false,
            },
        );

        assert_eq!(limits.reconcile_quota_resets(&hints, now), 1);
        assert!(limits.blocked_until("pro_reset", now).is_none());
        assert!(limits.usage.get("pro_reset").is_none());
        assert!(limits.blocked_until("team_24h", now).is_some());
    }

    #[test]
    fn reconcile_quota_resets_clears_dual_window_block_saved_without_window() {
        let now = 1_797_970_000;
        let mut limits = ImageLimits::default();
        // Plus account limited on 12-20 until 12-25, the block saved with no window length.
        let observed = now - 3 * 86400;
        for (id, resets_at) in [("plus_week", now + 2 * 86400), ("plus_day", now + 3600)] {
            limits.accounts.insert(id.into(), ImageLimit { resets_at, limit_window_minutes: None });
            limits.usage.insert(
                id.into(),
                ImageUsage {
                    used_percent: 100.0,
                    reset_at: Some(resets_at),
                    window_minutes: None,
                    observed_at: if id == "plus_week" { observed } else { now - 20 * 3600 },
                },
            );
        }
        let mut hints = BTreeMap::new();
        for id in ["plus_week", "plus_day"] {
            hints.insert(
                id.into(),
                QuotaResetHint {
                    weekly_reset_at: Some(now + 5 * 86400),
                    weekly_left: 52.0,
                    updated_at: now - 60,
                    is_weekly_only_pro: false,
                },
            );
        }
        assert_eq!(limits.reconcile_quota_resets(&hints, now), 1);
        assert!(limits.blocked_until("plus_week", now).is_none());
        // Ran under 24h from when it was seen: may be a dedicated pool, keep it.
        assert!(limits.blocked_until("plus_day", now).is_some());
    }
}

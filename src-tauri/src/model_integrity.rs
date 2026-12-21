//! 模型真伪检测：识别「请求旗舰模型、实际却由 luna 应答」的账号级静默降级。
//!
//! 上游返回体里的 `model` 只是原样回显请求值，不能当证据。用两级信号：
//! 1. 被动：`astra` / `sol` 的成功响应都带 `x-codex-safety-buffering-enabled`
//!    （HTTP 在响应头，WS 在 `codex.response.metadata` 事件），`luna` 不带
//!    （2026-12-21 实测）。它只是触发条件，单凭缺失不给账号定性。
//! 2. 主动：`gpt-6.3-astra` 原生支持音频输入，`luna` 会以 400 明确拒绝。
//!    只有这一条能把账号标成「已降级」。

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use crate::account::AccountStore;

pub const MARKER: &str = "x-codex-safety-buffering-enabled";
pub const PROBE_MODEL: &str = "gpt-6.3-astra";
/// 实测确认会带标记的模型。新模型先实测再加，避免把「本来就不带」当成降级。
const MARKED_MODELS: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-astra",
    "gpt-6-astra",
    "gpt-6.2-sol",
    "gpt-6.1-sol",
];
const MISSES_BEFORE_PROBE: u32 = 2;
const PROBE_COOLDOWN_SECS: i64 = 1800;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityStatus {
    Genuine,
    Suspected,
    Downgraded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelIntegrity {
    pub status: IntegrityStatus,
    /// 得出该结论时请求的模型
    pub model: String,
    /// Unix 秒；Client / Server 之间以较新的一方为准
    pub checked_at: i64,
    #[serde(default)]
    pub detail: String,
}

/// 用 `incoming` 覆盖 `local`，仅当它更新。返回是否发生变化。
pub fn merge_newer(local: &mut Option<ModelIntegrity>, incoming: Option<&ModelIntegrity>) -> bool {
    let Some(new) = incoming else { return false };
    if local.as_ref().is_some_and(|old| old.checked_at >= new.checked_at) {
        return false;
    }
    *local = Some(new.clone());
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Genuine,
    Downgraded,
    /// 限额、登录失效、网络错误等，不能说明模型真伪
    Inconclusive(String),
}

fn expects_marker(model: &str) -> bool {
    MARKED_MODELS.iter().any(|m| m.eq_ignore_ascii_case(model.trim()))
}

#[derive(Default)]
struct Watch {
    misses: u32,
    last_probe_at: i64,
}

impl Watch {
    /// 记一次观测，返回是否该发起主动探测。
    fn observe(&mut self, marker_present: bool, now: i64) -> bool {
        if marker_present {
            self.misses = 0;
            return false;
        }
        self.misses = self.misses.saturating_add(1);
        if self.misses < MISSES_BEFORE_PROBE || now - self.last_probe_at < PROBE_COOLDOWN_SECS {
            return false;
        }
        self.last_probe_at = now;
        true
    }
}

static WATCHES: LazyLock<Mutex<HashMap<String, Watch>>> = LazyLock::new(Default::default);

/// 单条 WebSocket 的逐轮观测：metadata 事件先于 `response.created` 到达，
/// 所以在一轮结束时清零，而不是在开始时。
#[derive(Default)]
pub struct WsTurn {
    model: Option<String>,
    marker: bool,
    produced: bool,
}

impl WsTurn {
    pub fn on_create(&mut self, model: &str) {
        *self = Self { model: Some(model.to_string()), ..Self::default() };
    }

    /// 一轮有产出且正常完成时返回 `(模型, 是否带标记)`。
    pub fn on_upstream(&mut self, text: &str) -> Option<(String, bool)> {
        if text.contains("\"codex.response.metadata\"") {
            self.marker |= text.contains(MARKER);
        } else if text.contains("\"type\":\"response.output_item.done\"") {
            self.produced = true;
        } else if text.contains("\"type\":\"response.completed\"") {
            let turn = std::mem::take(self);
            // 预热请求没有产出，不能拿来判断。
            return turn.model.filter(|_| turn.produced).map(|m| (m, turn.marker));
        }
        None
    }
}

/// 被动观测入口：只应对上游成功的响应调用。
pub fn observe(
    store: &Arc<Mutex<AccountStore>>,
    app: Option<&tauri::AppHandle>,
    account_id: &str,
    model: &str,
    marker_present: bool,
) {
    if account_id.is_empty() || !expects_marker(model) {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let should_probe = WATCHES
        .lock()
        .is_ok_and(|mut w| w.entry(account_id.to_string()).or_default().observe(marker_present, now));
    if marker_present {
        let recovered = store.lock().is_ok_and(|s| {
            s.accounts
                .get(account_id)
                .and_then(|a| a.model_integrity.as_ref())
                .is_some_and(|i| i.status != IntegrityStatus::Genuine && i.model == model)
        });
        if recovered {
            record(store, app, account_id, IntegrityStatus::Genuine, model, "正常使用中重新检测到旗舰模型标记");
        }
        return;
    }
    if !should_probe {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
    let (store, app) = (store.clone(), app.cloned());
    let (account_id, model) = (account_id.to_string(), model.to_string());
    handle.spawn(async move {
        println!("[ModelIntegrity] 账号 {account_id} 的 {model} 连续缺少旗舰标记，发起音频探测");
        let credentials = store.lock().ok().and_then(|s| {
            let auth = &s.accounts.get(&account_id)?.auth_json;
            Some((AccountStore::extract_access_token(auth)?, AccountStore::extract_account_id(auth)))
        });
        let outcome = match credentials {
            Some((token, chatgpt_id)) => probe(&account_id, &token, chatgpt_id.as_deref()).await,
            None => ProbeOutcome::Inconclusive("没有可用的 access token".into()),
        };
        let (status, seen_model, detail) = conclude_passive(&outcome, &model);
        record(&store, app.as_ref(), &account_id, status, &seen_model, &detail);
    });
}

fn conclude_passive(outcome: &ProbeOutcome, model: &str) -> (IntegrityStatus, String, String) {
    match outcome {
        ProbeOutcome::Downgraded => (IntegrityStatus::Downgraded, PROBE_MODEL.into(), "音频探测被拒绝".into()),
        ProbeOutcome::Genuine if model.eq_ignore_ascii_case(PROBE_MODEL) => {
            (IntegrityStatus::Genuine, PROBE_MODEL.into(), "音频探测通过".into())
        }
        // 探针只能证明 6.3-astra 是真的，不能替别的模型作证。
        ProbeOutcome::Genuine => (
            IntegrityStatus::Suspected,
            model.into(),
            format!("{PROBE_MODEL} 探测正常，但该模型连续缺少旗舰标记"),
        ),
        ProbeOutcome::Inconclusive(why) => {
            (IntegrityStatus::Suspected, model.into(), format!("连续缺少旗舰标记，探测未得出结论：{why}"))
        }
    }
}

pub fn record(
    store: &Arc<Mutex<AccountStore>>,
    app: Option<&tauri::AppHandle>,
    account_id: &str,
    status: IntegrityStatus,
    model: &str,
    detail: &str,
) {
    let mut changed = false;
    if let Ok(mut s) = store.lock() {
        if let Some(acc) = s.accounts.get_mut(account_id) {
            // 已确认降级后，一次没结论的复测不足以推翻它。
            let keep = status == IntegrityStatus::Suspected
                && acc.model_integrity.as_ref().is_some_and(|i| i.status == IntegrityStatus::Downgraded);
            if acc.is_chatgpt_oauth() && !keep {
                acc.model_integrity = Some(ModelIntegrity {
                    status,
                    model: model.to_string(),
                    checked_at: chrono::Utc::now().timestamp(),
                    detail: detail.to_string(),
                });
                changed = true;
                let _ = s.save();
            }
        }
    }
    if changed {
        println!("[ModelIntegrity] 账号 {account_id} → {status:?}（{model}：{detail}）");
        if let Some(app) = app {
            use tauri::Emitter as _;
            let _ = app.emit("accounts-updated", ());
        }
    }
}

/// 1 秒 440Hz 单声道 16kHz PCM16 WAV。
fn tone_wav() -> Vec<u8> {
    const RATE: u32 = 16_000;
    let data_len = RATE * 2;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..RATE {
        let t = i as f32 / RATE as f32;
        let sample = (t * 440.0 * std::f32::consts::TAU).sin() * 8000.0;
        wav.extend_from_slice(&(sample as i16).to_le_bytes());
    }
    wav
}

/// 走该账号自己绑定的出口节点和 UA；节点缺失时报错，不回退默认 IP。
pub async fn probe(store_id: &str, access_token: &str, chatgpt_account_id: Option<&str>) -> ProbeOutcome {
    let client = match crate::proxy_nodes::http_client_for_account_id(store_id) {
        Ok(client) => client,
        Err(e) => return ProbeOutcome::Inconclusive(e),
    };
    let audio = base64::engine::general_purpose::STANDARD.encode(tone_wav());
    let body = serde_json::json!({
        "model": PROBE_MODEL,
        "instructions": "You are a helpful assistant.",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [
                { "type": "input_text", "text": "What do you hear? Answer in five words." },
                { "type": "input_audio", "audio_url": format!("data:audio/wav;base64,{audio}") },
            ],
        }],
        "reasoning": { "effort": "low" },
        "store": false,
        "stream": true,
    });
    let mut req = client
        .post("https://chatgpt.com/backend-api/codex/responses")
        .bearer_auth(access_token)
        .header("originator", crate::codex_ua::CODEX_ORIGINATOR)
        .header("User-Agent", crate::codex_ua::codex_user_agent_for_account_id(store_id))
        .header("Accept", "text/event-stream")
        .timeout(std::time::Duration::from_secs(60))
        .json(&body);
    if let Some(id) = chatgpt_account_id.filter(|id| !id.is_empty()) {
        req = req.header("ChatGPT-Account-Id", id);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            match resp.text().await {
                Ok(text) => classify(status, &text),
                Err(e) => ProbeOutcome::Inconclusive(format!("读取响应失败：{}", e.without_url())),
            }
        }
        Err(e) => ProbeOutcome::Inconclusive(format!("请求失败：{}", e.without_url())),
    }
}

fn classify(status: u16, body: &str) -> ProbeOutcome {
    match status {
        200 if body.contains("\"type\":\"response.completed\"") => ProbeOutcome::Genuine,
        200 => ProbeOutcome::Inconclusive("响应未正常完成（可能过载）".into()),
        400 if body.contains("Audio input is not supported") => ProbeOutcome::Downgraded,
        401 | 403 => ProbeOutcome::Inconclusive(format!("登录失效或无权限（HTTP {status}）")),
        429 => ProbeOutcome::Inconclusive("额度已用完，恢复后再测".into()),
        _ => ProbeOutcome::Inconclusive(format!("上游返回 HTTP {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(status: IntegrityStatus, checked_at: i64) -> ModelIntegrity {
        ModelIntegrity { status, model: PROBE_MODEL.into(), checked_at, detail: String::new() }
    }

    #[test]
    fn only_explicit_audio_rejection_means_downgraded() {
        let rejected = r#"{"error":{"code":"invalid_value","message":"Audio input is not supported by this model."}}"#;
        assert_eq!(classify(400, rejected), ProbeOutcome::Downgraded);
        assert_eq!(classify(200, r#"data: {"type":"response.completed"}"#), ProbeOutcome::Genuine);
        for (status, body) in [
            (400, r#"{"error":{"message":"Missing required parameter"}}"#),
            (200, r#"data: {"type":"response.failed","response":{"error":{"code":"server_is_overloaded"}}}"#),
            (429, "usage_limit_reached"),
            (401, ""),
            (502, ""),
        ] {
            assert!(matches!(classify(status, body), ProbeOutcome::Inconclusive(_)), "{status} {body}");
        }
    }

    #[test]
    fn passive_misses_trigger_one_probe_per_cooldown() {
        let mut w = Watch::default();
        let t = 1_800_000_000;
        assert!(!w.observe(false, t));
        assert!(!w.observe(true, t), "出现标记应清零");
        assert!(!w.observe(false, t));
        assert!(w.observe(false, t));
        assert!(!w.observe(false, t + 60));
        assert!(w.observe(false, t + PROBE_COOLDOWN_SECS));
    }

    #[test]
    fn luna_and_unknown_models_are_never_judged() {
        assert!(expects_marker("gpt-6.3-astra"));
        assert!(expects_marker("gpt-6.2-sol"));
        for m in ["gpt-6-luna", "gpt-5.6-luna", "gpt-7-astra", ""] {
            assert!(!expects_marker(m), "{m}");
        }
    }

    #[test]
    fn ws_turn_reads_marker_from_metadata_and_resets_between_turns() {
        let meta = r#"{"type":"codex.response.metadata","headers":{"x-codex-safety-buffering-enabled":"true"}}"#;
        let item = r#"{"type":"response.output_item.done"}"#;
        let done = r#"{"type":"response.completed","response":{}}"#;
        let mut turn = WsTurn::default();
        turn.on_create("gpt-6.3-astra");
        assert_eq!(turn.on_upstream(meta), None);
        turn.on_upstream(item);
        assert_eq!(turn.on_upstream(done), Some(("gpt-6.3-astra".into(), true)));

        turn.on_create("gpt-6.3-astra");
        turn.on_upstream(item);
        assert_eq!(turn.on_upstream(done), Some(("gpt-6.3-astra".into(), false)));

        // 无产出的预热轮不参与判断
        turn.on_create("gpt-6.3-astra");
        assert_eq!(turn.on_upstream(done), None);
    }

    #[test]
    fn probe_cannot_vouch_for_other_models() {
        assert_eq!(conclude_passive(&ProbeOutcome::Genuine, PROBE_MODEL).0, IntegrityStatus::Genuine);
        assert_eq!(conclude_passive(&ProbeOutcome::Genuine, "gpt-6.2-sol").0, IntegrityStatus::Suspected);
        assert_eq!(conclude_passive(&ProbeOutcome::Downgraded, "gpt-6.2-sol").0, IntegrityStatus::Downgraded);
    }

    #[test]
    fn sync_keeps_the_newer_verdict() {
        let mut local = Some(at(IntegrityStatus::Downgraded, 20));
        assert!(!merge_newer(&mut local, None));
        assert!(!merge_newer(&mut local, Some(&at(IntegrityStatus::Genuine, 10))));
        assert!(merge_newer(&mut local, Some(&at(IntegrityStatus::Genuine, 30))));
        assert_eq!(local.unwrap().status, IntegrityStatus::Genuine);
    }

    #[test]
    fn tone_is_a_well_formed_wav() {
        let wav = tone_wav();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav.len(), 44 + 32_000);
    }
}

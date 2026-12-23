//! Only transform inline PNGs in outbound Codex tool results. Never edit the rollout.
use crate::account::AccountStore;
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::Bytes;
use image::{codecs::jpeg::JpegEncoder, ImageFormat, ImageReader};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Cursor;
use std::sync::{LazyLock, RwLock};
use tokio_tungstenite::tungstenite::Message;

const PNG: &str = "data:image/png;base64,";
const MIN_SIZE: usize = 48 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PreviewSettings {
    pub enabled: bool,
    pub all_chats: bool,
    pub show_archived: bool,
    pub chat_ids: Vec<String>,
    pub projects: Vec<String>,
    pub extra_homes: Vec<String>,
    pub max_edge: u32,
    pub quality: u8,
    pub keep_recent: usize,
}

impl Default for PreviewSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            all_chats: false,
            show_archived: false,
            chat_ids: Vec::new(),
            projects: Vec::new(),
            extra_homes: Vec::new(),
            max_edge: 1920,
            quality: 90,
            keep_recent: 0,
        }
    }
}

impl PreviewSettings {
    fn validate(&self) -> Result<(), String> {
        if !matches!(self.max_edge, 1280 | 1600 | 1920 | 2560)
            || !(85..=95).contains(&self.quality)
            || !matches!(self.keep_recent, 0 | 1 | 2 | 3 | 5 | 10)
            || self
                .chat_ids
                .iter()
                .any(|id| uuid::Uuid::parse_str(id).is_err())
            || self.projects.iter().any(|dir| dir.trim().is_empty())
            || self
                .extra_homes
                .iter()
                .any(|dir| !std::path::Path::new(dir).is_absolute())
        {
            return Err("图像优化设置无效。".into());
        }
        Ok(())
    }

    fn matches(&self, id: Option<&str>) -> bool {
        if !self.enabled {
            return false;
        }
        if self.all_chats {
            return true;
        }
        let Some(id) = id else { return false };
        self.chat_ids.iter().any(|key| key == id)
            || (!self.projects.is_empty()
                && crate::codex_sessions::session_project(id, &self.extra_homes)
                    .is_some_and(|path| self.projects.contains(&path)))
    }
}

// Local-only. Never put thread IDs or paths in the account store or its sync/export payload.
fn path() -> std::path::PathBuf {
    AccountStore::config_path().with_file_name("tool-previews.json")
}

fn load() -> Result<PreviewSettings, String> {
    match std::fs::read(path()) {
        Ok(data) => {
            let settings: PreviewSettings =
                serde_json::from_slice(&data).map_err(|e| e.to_string())?;
            settings.validate()?;
            Ok(settings)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PreviewSettings::default()),
        Err(e) => Err(e.to_string()),
    }
}

static SETTINGS: LazyLock<RwLock<Result<PreviewSettings, String>>> =
    LazyLock::new(|| RwLock::new(load()));

#[tauri::command]
pub fn get_tool_previews() -> Result<PreviewSettings, String> {
    SETTINGS.read().map_err(|e| e.to_string())?.clone()
}

#[tauri::command]
pub fn save_tool_previews(settings: PreviewSettings) -> Result<(), String> {
    settings.validate()?;
    let path = path();
    let data = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut current = SETTINGS.write().map_err(|e| e.to_string())?;
    crate::account::replace_config(&path, &data)?;
    *current = Ok(settings);
    Ok(())
}

pub fn thread_id(headers: &hyper::HeaderMap) -> Option<String> {
    [
        "thread-id",
        "thread_id",
        "session-id",
        "session_id",
        "x-session-id",
    ]
    .iter()
    .find_map(|name| {
        headers
            .get(*name)?
            .to_str()
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

// Preserve small type on narrow or very long screenshots. The requested
// edge is a target, never a reason to shrink a mobile page to a thin strip.
fn target_edge(width: u32, height: u32, requested: u32) -> u32 {
    let long = width.max(height);
    let short = width.min(height);
    if short <= 800 {
        return long;
    }
    let legible = (u64::from(long) * 800).div_ceil(u64::from(short)) as u32;
    requested
        .clamp(1280, 2560)
        .max(legible)
        .max(long - long / 3)
        .min(long)
}

fn preview(url: &str, settings: &PreviewSettings) -> Option<String> {
    let data = url.strip_prefix(PNG)?;
    if !(MIN_SIZE..=12 * 1024 * 1024).contains(&data.len()) {
        return None;
    }
    let png = STANDARD.decode(data).ok()?;
    let (width, height) = ImageReader::with_format(Cursor::new(&png), ImageFormat::Png)
        .into_dimensions()
        .ok()?;
    if width == 0
        || height == 0
        || width.max(height) > 16_384
        || u64::from(width) * u64::from(height) > 8_000_000
        || png.windows(4).any(|chunk| chunk == b"acTL")
    {
        return None;
    }
    let image = image::load_from_memory_with_format(&png, ImageFormat::Png).ok()?;
    if image.color().has_alpha() && image.to_rgba8().pixels().any(|pixel| pixel[3] != 255) {
        return None;
    }
    let edge = target_edge(width, height, settings.max_edge);
    let small = if width.max(height) > edge {
        image.resize(edge, edge, image::imageops::FilterType::Lanczos3)
    } else {
        image
    };
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, settings.quality.clamp(85, 95))
        .encode_image(&small.to_rgb8())
        .ok()?;
    if jpeg.len() >= png.len() * 9 / 10 {
        return None;
    }
    Some(format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg)))
}

fn rewrite(body: &[u8], header_id: Option<&str>, settings: &PreviewSettings) -> Option<String> {
    let mut root: Value = serde_json::from_slice(body).ok()?;
    let request = if root.get("response").is_some_and(Value::is_object) {
        &mut root["response"]
    } else {
        &mut root
    };
    let key = request.get("prompt_cache_key").and_then(Value::as_str);
    if !settings.matches(header_id.or(key)) {
        return None;
    }
    let mut changed = 0;
    let mut keep = settings.keep_recent;
    for item in request.get_mut("input")?.as_array_mut()?.iter_mut().rev() {
        if !matches!(
            item["type"].as_str(),
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            continue;
        }
        let Some(parts) = item.get_mut("output").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut().rev() {
            if part["type"] != "input_image" {
                continue;
            }
            if keep > 0 {
                keep -= 1;
                continue;
            }
            if let Some(url) = part["image_url"]
                .as_str()
                .and_then(|s| preview(s, settings))
            {
                part["image_url"] = Value::String(url);
                changed += 1;
            }
        }
    }
    if changed == 0 {
        return None;
    }
    let result = serde_json::to_string(&root).ok()?;
    if result.len() >= body.len() {
        return None;
    }
    println!(
        "[Proxy] Tool previews: {changed} images, {} -> {} bytes",
        body.len(),
        result.len()
    );
    Some(result)
}

// Snapshot the current configuration per request, including on an already open socket.
// Decode off the async executor, with at most two concurrent image jobs.
async fn prepare(id: Option<&str>, body: &[u8]) -> Option<String> {
    static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    if body.len() < MIN_SIZE {
        return None;
    }
    let settings = {
        let current = SETTINGS.read().ok()?;
        let options = current.as_ref().ok()?;
        if !options.enabled {
            return None;
        }
        options.clone()
    };
    if !body.windows(PNG.len()).any(|w| w == PNG.as_bytes()) {
        return None;
    }
    let permit = SLOTS.acquire().await.ok()?;
    let id = id.map(str::to_owned);
    let data = body.to_vec();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        rewrite(&data, id.as_deref(), &settings)
    })
    .await
    .ok()
    .flatten()
}

pub async fn http(headers: &mut hyper::HeaderMap, decoded: &mut Bytes, body: &mut Bytes) {
    if let Some(compact) = prepare(thread_id(headers).as_deref(), decoded).await {
        headers.remove(hyper::header::CONTENT_LENGTH);
        headers.remove(hyper::header::CONTENT_ENCODING);
        *body = Bytes::from(compact);
        *decoded = body.clone();
    }
}

pub async fn frame(id: Option<&str>, message: Message) -> Message {
    if let Message::Text(text) = &message {
        if let Some(compact) = prepare(id, text.as_bytes()).await {
            return Message::Text(compact.into());
        }
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn screenshot() -> String {
        let pixels = image::RgbImage::from_fn(1024, 256, |x, y| {
            image::Rgb([(x * y) as u8, (x ^ y) as u8, (x + 3 * y) as u8])
        });
        let mut bytes = Cursor::new(Vec::new());
        pixels.write_to(&mut bytes, ImageFormat::Png).unwrap();
        format!("{PNG}{}", STANDARD.encode(bytes.into_inner()))
    }

    #[test]
    fn archive_visibility_defaults_off_and_preserves_selection() {
        let mut settings: PreviewSettings =
            serde_json::from_value(json!({"enabled": true, "chat_ids": ["picked"]})).unwrap();
        assert!(!settings.show_archived);
        assert!(settings.matches(Some("picked")));
        settings.show_archived = true;
        let saved = serde_json::to_vec(&settings).unwrap();
        let restored: PreviewSettings = serde_json::from_slice(&saved).unwrap();
        assert!(restored.show_archived);
        assert!(restored.matches(Some("picked")));
        assert!(!restored.matches(Some("other")));
    }

    #[test]
    fn disabled_and_empty_selection_are_pass_through() {
        let mut config: PreviewSettings = serde_json::from_str("{}").unwrap();
        assert!(!config.enabled);
        config.chat_ids.push("picked".into());
        assert!(!config.matches(Some("picked")));
        config.enabled = true;
        assert!(config.matches(Some("picked")));
        assert!(!config.matches(Some("another")));
        assert!(!config.matches(None));
        config.chat_ids.clear();
        assert!(!config.matches(Some("picked")));
        config.all_chats = true;
        assert!(config.matches(None));
        assert!(rewrite(b"invalid JSON", None, &config).is_none());
        assert!(preview("https://example.invalid/screen.png", &config).is_none());
        assert!(preview(&format!("{PNG}{}", "!".repeat(MIN_SIZE)), &config).is_none());
    }

    #[test]
    fn only_older_tool_pngs_in_the_selected_chat_change() {
        let part = json!({"type":"input_image", "image_url":screenshot(), "detail":"high"});
        let input = json!([
            {"type":"message","role":"user","content":[part]},
            {"type":"function_call_output","output":[part,{"type":"input_text","text":"ok"}]},
            {"type":"custom_tool_call_output","output":[part,part]}
        ]);
        let request = json!({"prompt_cache_key":"picked","input":input});
        let config = PreviewSettings {
            enabled: true,
            chat_ids: vec!["picked".into()],
            keep_recent: 2,
            ..Default::default()
        };
        let raw = serde_json::to_vec(&request).unwrap();
        assert!(rewrite(&raw, Some("another"), &config).is_none());
        let compact = rewrite(&raw, None, &config).unwrap();
        assert!(compact.len() < raw.len());
        let result: Value = serde_json::from_str(&compact).unwrap();
        let data = result["input"][1]["output"][0]["image_url"]
            .as_str()
            .unwrap();
        let jpeg = STANDARD
            .decode(data.strip_prefix("data:image/jpeg;base64,").unwrap())
            .unwrap();
        let img = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (1024, 256));
        let mut expected = request.clone();
        expected["input"][1]["output"][0]["image_url"] = json!(data);
        assert_eq!(expected, result);
        let nested =
            serde_json::to_vec(&json!({"type":"response.create","response":request})).unwrap();
        let ws: Value =
            serde_json::from_str(&rewrite(&nested, Some("picked"), &config).unwrap()).unwrap();
        assert_eq!(ws["response"], result);
    }

    #[test]
    fn global_mode_does_not_depend_on_discovery_or_thread_identity() {
        let config = PreviewSettings {
            enabled: true,
            all_chats: true,
            extra_homes: vec![std::env::temp_dir()
                .join(uuid::Uuid::new_v4().to_string())
                .to_string_lossy()
                .into_owned()],
            ..Default::default()
        };
        let request = json!({"input":[{"type":"function_call_output","output":[
            {"type":"input_image","image_url":screenshot()}
        ]}]});
        let body = serde_json::to_vec(&request).unwrap();
        assert!(rewrite(&body, None, &config).is_some());
        let mut selected = config;
        selected.all_chats = false;
        selected.projects.push("unknown".to_owned());
        assert!(rewrite(&body, None, &selected).is_none());
        assert!(rewrite(&body, Some("unrecognized"), &selected).is_none());
    }

    #[test]
    fn keep_text_readable_on_phones_long_pages_and_desktop_captures() {
        assert_eq!(target_edge(390, 844, 1280), 844);
        assert_eq!(target_edge(409, 5120, 1280), 5120);
        assert_eq!(target_edge(1920, 1080, 1280), 1423);
        assert_eq!(target_edge(1164, 2560, 1920), 1920);
        assert_eq!(target_edge(3840, 1800, 1280), 2560);
        let mut settings = PreviewSettings::default();
        assert!(settings.validate().is_ok());
        settings.quality = 20;
        assert!(settings.validate().is_err());
        settings.quality = 90;
        settings.max_edge = 100;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn transparent_tool_results_and_small_images_stay_original() {
        let config = PreviewSettings::default();
        let pixels = image::RgbaImage::from_fn(512, 512, |x, y| {
            image::Rgba([
                (x * y) as u8,
                (x ^ y) as u8,
                (x + 3 * y) as u8,
                if x == 0 { 0 } else { 255 },
            ])
        });
        let mut bytes = Cursor::new(Vec::new());
        pixels.write_to(&mut bytes, ImageFormat::Png).unwrap();
        let data = STANDARD.encode(bytes.into_inner());
        assert!(data.len() > MIN_SIZE);
        assert!(preview(&format!("{PNG}{data}"), &config).is_none());
        assert!(preview(&format!("{PNG}AAAA"), &config).is_none());
    }

    #[test]
    fn thread_header_wins_over_transport_session() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert("session_id", "transport".parse().unwrap());
        headers.insert("thread-id", "chat".parse().unwrap());
        assert_eq!(thread_id(&headers).as_deref(), Some("chat"));
    }
}

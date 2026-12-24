//! 此设置只保存在本机，不随账号同步。切换时不重启正在处理请求的代理。
use crate::account::{replace_config, AccountStore};
use std::path::{Path, PathBuf};

fn path() -> PathBuf {
    AccountStore::config_path().with_file_name("graphics-compatibility.json")
}

// 手动选择沿用旧的布尔值。自动恢复标记和新值一起原子写入，避免反复切换。
#[derive(Clone, Copy, serde::Deserialize, serde::Serialize, Debug, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
enum Preference {
    Manual(bool),
    Recovered { fallback: bool },
}

impl Preference {
    fn enabled(self) -> bool {
        match self {
            Self::Manual(value) | Self::Recovered { fallback: value } => value,
        }
    }
}

static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn load(path: &Path) -> Result<Preference, String> {
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Preference::Manual(false)),
        Err(e) => Err(e.to_string()),
    }
}

fn save(path: &Path, preference: Preference) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string(&preference).map_err(|e| e.to_string())?;
    replace_config(path, &format!("{json}\n"))
}

// WebKit 在创建进程时读取此选项。切勿在运行中切换硬件加速策略，
// 部分驱动在窗口隐藏后重新显示时会导致 WebKit 子进程崩溃。
#[cfg(target_os = "linux")]
static CPU_REQUESTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
pub fn can_select_renderer() -> bool {
    CPU_REQUESTED.get().is_some()
}

#[cfg(target_os = "linux")]
pub fn configure_before_startup() {
    const KEY: &str = "WEBKIT_SKIA_ENABLE_CPU_RENDERING";
    // 尊重启动器指定的环境变量。仅在主线程启动 Tauri 前执行一次。
    if std::env::var_os(KEY).is_some() {
        return;
    }
    let enabled = load(&path()).is_ok_and(Preference::enabled);
    if enabled {
        std::env::set_var(KEY, "1");
    }
    let _ = CPU_REQUESTED.set(enabled);
}

#[cfg(target_os = "linux")]
fn recover(path: &Path, requested: Option<bool>) -> Result<Option<bool>, String> {
    let Some(current) = requested else {
        return Ok(None);
    };
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    // 保留用户已为下次启动选择的模式。自动切换后，只有手动选择才能再次启用恢复。
    if load(path)? != Preference::Manual(current) {
        return Ok(None);
    }
    save(path, Preference::Recovered { fallback: !current })?;
    Ok(Some(!current))
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct CrashWindow {
    last: Option<std::time::Instant>,
    count: u8,
}

#[cfg(target_os = "linux")]
impl CrashWindow {
    fn record(&mut self, now: std::time::Instant) -> u8 {
        if self
            .last
            .is_none_or(|last| now.duration_since(last).as_secs() >= 60)
        {
            self.count = 0;
        }
        self.last = Some(now);
        self.count = self.count.saturating_add(1);
        self.count
    }
}

#[cfg(target_os = "linux")]
fn notify(app: &tauri::AppHandle, message: &str) {
    use tauri_plugin_dialog::DialogExt;
    app.dialog()
        .message(message)
        .title(crate::i18n::APP_NAME)
        .show(|_| {});
}

#[cfg(target_os = "linux")]
pub fn select_from_tray(app: &tauri::AppHandle, enabled: bool) {
    use tauri::Emitter;
    let labels = crate::i18n::graphics();
    match set_graphics_compatibility(enabled) {
        Ok(status) => {
            let _ = app.emit_to("main", "graphics-changed", status);
            notify(app, labels.saved);
        }
        Err(error) => {
            eprintln!("[Graphics] {error}");
            notify(app, labels.failed);
        }
    }
}

// 只监控主窗口的 WebKit 崩溃。没有首帧、隐藏、正常退出或内存限制都不能证明渲染失败。
#[cfg(target_os = "linux")]
pub fn watch_main_window(window: &tauri::WebviewWindow) {
    use tauri::Manager;
    use webkit2gtk::{WebProcessTerminationReason, WebViewExt};

    let app = window.app_handle().clone();
    if let Err(error) = window.with_webview(move |webview| {
        let crashes = std::cell::RefCell::new(CrashWindow::default());
        webview
            .inner()
            .connect_web_process_terminated(move |view, reason| {
                if reason != WebProcessTerminationReason::Crashed {
                    return;
                }
                let count = crashes.borrow_mut().record(std::time::Instant::now());
                if count > 2 {
                    eprintln!("[Graphics] Repeated WebKit crash, skipping reload");
                    return;
                }
                if count == 2 {
                    let labels = crate::i18n::graphics();
                    let message = match recover(&path(), CPU_REQUESTED.get().copied()) {
                        Ok(Some(true)) => labels.enabled,
                        Ok(Some(false)) => labels.disabled,
                        Ok(None) => labels.unchanged,
                        Err(error) => {
                            eprintln!("[Graphics] {error}");
                            labels.failed
                        }
                    };
                    notify(&app, message);
                }
                eprintln!("[Graphics] WebKit crashed, reloading main window");
                view.reload();
            });
    }) {
        eprintln!("[Graphics] {error}");
    }
}

#[derive(Clone, serde::Serialize)]
pub struct GraphicsStatus {
    enabled: bool,
    recovered: bool,
    // None 表示平台不支持或已由外部环境配置。
    cpu_requested: Option<bool>,
}

fn status(preference: Preference) -> GraphicsStatus {
    GraphicsStatus {
        enabled: preference.enabled(),
        recovered: matches!(preference, Preference::Recovered { .. }),
        #[cfg(target_os = "linux")]
        cpu_requested: CPU_REQUESTED.get().copied(),
        #[cfg(not(target_os = "linux"))]
        cpu_requested: None,
    }
}

#[tauri::command]
pub fn get_graphics_status() -> Result<GraphicsStatus, String> {
    load(&path()).map(status)
}

#[tauri::command]
pub fn set_graphics_compatibility(enabled: bool) -> Result<GraphicsStatus, String> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let preference = Preference::Manual(enabled);
    save(&path(), preference)?;
    Ok(status(preference))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graphics_default_toggle_and_invalid_settings() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let file = dir.join("graphics.json");
        assert!(!load(&file).unwrap().enabled());
        for enabled in [true, false] {
            save(&file, Preference::Manual(enabled)).unwrap();
            assert_eq!(load(&file).unwrap(), Preference::Manual(enabled));
        }
        std::fs::write(&file, b"invalid").unwrap();
        assert!(load(&file).is_err());
        assert!(save(&file.join("child"), Preference::Manual(true)).is_err());
        #[cfg(target_os = "linux")]
        assert!(recover(&file, Some(false)).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"invalid");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_respects_overrides_and_never_oscillates_across_launches() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let file = dir.join("graphics.json");
        for current in [false, true] {
            assert_eq!(recover(&file, None).unwrap(), None);
            assert_eq!(recover(&file, Some(!current)).unwrap(), None);
            assert_eq!(recover(&file, Some(current)).unwrap(), Some(!current));
            assert_eq!(recover(&file, Some(current)).unwrap(), None);
            assert_eq!(recover(&file, Some(!current)).unwrap(), None);
            let restored = status(load(&file).unwrap());
            assert!(restored.recovered);
            assert_eq!(restored.enabled, !current);
            save(&file, Preference::Manual(!current)).unwrap();
            assert!(!status(load(&file).unwrap()).recovered);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn repeated_crashes_stop_reloads_until_a_quiet_minute() {
        use std::time::{Duration, Instant};
        let mut crashes = CrashWindow::default();
        let start = Instant::now();
        for (elapsed, expected) in [(0, 1), (59, 2), (61, 3), (121, 1)] {
            assert_eq!(
                crashes.record(start + Duration::from_secs(elapsed)),
                expected
            );
        }
    }
}

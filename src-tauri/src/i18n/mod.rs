mod en;
mod ru;
#[allow(dead_code)]
mod zh_cn;

use en::EnglishLocale;
use ru::RussianLocale;
use std::sync::RwLock;
use zh_cn::ChineseLocale;

pub const APP_NAME: &str = "Codex Switcher";

#[cfg(target_os = "linux")]
pub struct GraphicsLabels {
    pub menu: &'static str,
    pub normal: &'static str,
    pub compat: &'static str,
    pub saved: &'static str,
    pub failed: &'static str,
    pub enabled: &'static str,
    pub disabled: &'static str,
    pub unchanged: &'static str,
}

#[cfg(target_os = "linux")]
pub fn graphics() -> GraphicsLabels {
    active_locale().graphics()
}

trait BackendLocale: Sync {
    #[cfg(target_os = "linux")]
    fn graphics(&self) -> GraphicsLabels;
    fn oauth_success_html(&self) -> &'static str;
    fn oauth_failure_response(&self) -> &'static str;
    fn tray_tooltip_logged_out(&self) -> String;
    fn tray_tooltip_account(&self, name: &str, five_hour_left: f64, weekly_left: f64) -> String;
    fn tray_show_main(&self) -> &'static str;
    fn tray_next_account(&self) -> &'static str;
    fn tray_quit(&self) -> &'static str;
    fn notification_account_banned_subtitle(&self) -> &'static str;
    fn notification_auto_switch_subtitle(&self) -> &'static str;
    fn injected_switch_message(&self, account_name: &str) -> String;
    fn referral_unsupported_program(&self) -> &'static str;
    fn referral_uncertain_send_suffix(&self) -> &'static str;
    fn referral_network_error(&self, error: &reqwest::Error, uncertain: &str) -> String;
    fn referral_non_json_response(&self, status: u16, uncertain: &str) -> String;
    fn referral_upstream_rejected(&self) -> &'static str;
    fn referral_failed_emails(&self, emails: &serde_json::Value) -> String;
    fn referral_unrecognized_response(&self, uncertain: &str) -> String;
    fn referral_missing_items(&self) -> &'static str;
    fn referral_no_available_campaign(&self) -> &'static str;
}

const RUSSIAN_LOCALE: RussianLocale = RussianLocale;
const CHINESE_LOCALE: ChineseLocale = ChineseLocale;
const ENGLISH_LOCALE: EnglishLocale = EnglishLocale;

struct BackendLocaleDefinition {
    code: &'static str,
    language_prefixes: &'static [&'static str],
    locale: &'static dyn BackendLocale,
}

static BACKEND_LOCALES: &[BackendLocaleDefinition] = &[
    BackendLocaleDefinition {
        code: "en",
        language_prefixes: &["en"],
        locale: &ENGLISH_LOCALE,
    },
    BackendLocaleDefinition {
        code: "zh-CN",
        language_prefixes: &["zh"],
        locale: &CHINESE_LOCALE,
    },
    BackendLocaleDefinition {
        code: "ru",
        language_prefixes: &["ru"],
        locale: &RUSSIAN_LOCALE,
    },
];

static ACTIVE_LOCALE: RwLock<Option<&'static dyn BackendLocale>> = RwLock::new(None);

fn locale_by_code(code: &str) -> Option<&'static dyn BackendLocale> {
    BACKEND_LOCALES
        .iter()
        .find(|entry| entry.code.eq_ignore_ascii_case(code))
        .map(|entry| entry.locale)
}

fn active_locale() -> &'static dyn BackendLocale {
    if let Ok(active) = ACTIVE_LOCALE.read() {
        if let Some(locale) = *active {
            return locale;
        }
    }
    let language = std::env::var("LANG").unwrap_or_default().to_lowercase();
    BACKEND_LOCALES
        .iter()
        .find(|entry| {
            entry
                .language_prefixes
                .iter()
                .any(|prefix| language.starts_with(prefix))
        })
        .map(|entry| entry.locale)
        .unwrap_or(&CHINESE_LOCALE)
}

#[tauri::command]
pub fn set_app_locale(app: tauri::AppHandle, locale: String) -> Result<(), String> {
    let selected = locale_by_code(&locale)
        .ok_or_else(|| format!("Unsupported application locale: {locale}"))?;
    *ACTIVE_LOCALE.write().map_err(|error| error.to_string())? = Some(selected);
    crate::tray::update_tray_native_menu(&app).map_err(|error| error.to_string())?;
    crate::tray::update_tray_menu(&app);
    Ok(())
}

fn is_generic_locale(locale: &str) -> bool {
    matches!(
        locale.trim().to_ascii_lowercase().as_str(),
        "c" | "c.utf-8" | "posix"
    )
}

fn locale_from_environment() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty() && !is_generic_locale(value))
}

#[cfg(target_os = "linux")]
fn locale_from_system_file() -> Option<String> {
    let contents = std::fs::read_to_string("/etc/default/locale").ok()?;
    contents.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        if name.trim() != "LANG" {
            return None;
        }
        let value = value.trim().trim_matches(['"', '\'']);
        (!value.is_empty() && !is_generic_locale(value)).then(|| value.to_string())
    })
}

#[cfg(target_os = "macos")]
fn locale_from_system_file() -> Option<String> {
    let output = std::process::Command::new("defaults")
        .args(["read", "-g", "AppleLocale"])
        .output()
        .ok()?;
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!value.is_empty() && !is_generic_locale(&value)).then_some(value)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn locale_from_system_file() -> Option<String> {
    None
}

#[tauri::command]
pub fn get_system_locale() -> Option<String> {
    locale_from_environment().or_else(locale_from_system_file)
}

pub fn oauth_success_html() -> &'static str {
    active_locale().oauth_success_html()
}

pub fn oauth_failure_response() -> &'static str {
    active_locale().oauth_failure_response()
}

pub fn tray_tooltip_logged_out() -> String {
    active_locale().tray_tooltip_logged_out()
}

pub fn tray_tooltip_account(name: &str, five_hour_left: f64, weekly_left: f64) -> String {
    active_locale().tray_tooltip_account(name, five_hour_left, weekly_left)
}

pub fn tray_tooltip_default() -> String {
    APP_NAME.to_string()
}

pub fn tray_show_main() -> &'static str {
    active_locale().tray_show_main()
}

pub fn tray_next_account() -> &'static str {
    active_locale().tray_next_account()
}

pub fn tray_quit() -> &'static str {
    active_locale().tray_quit()
}

pub fn notification_account_banned_subtitle() -> &'static str {
    active_locale().notification_account_banned_subtitle()
}

pub fn notification_auto_switch_subtitle() -> &'static str {
    active_locale().notification_auto_switch_subtitle()
}

pub fn injected_switch_message(account_name: &str) -> String {
    active_locale().injected_switch_message(account_name)
}

pub fn referral_unsupported_program() -> &'static str {
    active_locale().referral_unsupported_program()
}

pub fn referral_uncertain_send_suffix() -> &'static str {
    active_locale().referral_uncertain_send_suffix()
}

pub fn referral_network_error(error: &reqwest::Error, uncertain: &str) -> String {
    active_locale().referral_network_error(error, uncertain)
}

pub fn referral_non_json_response(status: u16, uncertain: &str) -> String {
    active_locale().referral_non_json_response(status, uncertain)
}

pub fn referral_upstream_rejected() -> &'static str {
    active_locale().referral_upstream_rejected()
}

pub fn referral_failed_emails(emails: &serde_json::Value) -> String {
    active_locale().referral_failed_emails(emails)
}

pub fn referral_unrecognized_response(uncertain: &str) -> String {
    active_locale().referral_unrecognized_response(uncertain)
}

pub fn referral_missing_items() -> &'static str {
    active_locale().referral_missing_items()
}

pub fn referral_no_available_campaign() -> &'static str {
    active_locale().referral_no_available_campaign()
}

#[cfg(test)]
mod tests {
    use super::locale_by_code;

    #[test]
    fn english_native_ui_preserves_account_identity() {
        let locale = locale_by_code("en").unwrap();
        assert_eq!(locale.tray_show_main(), "Open main window");
        assert!(locale.oauth_success_html().contains("lang=\"en\""));
        assert!(locale
            .tray_tooltip_account("生产账号A", 73.0, 42.0)
            .contains("生产账号A"));
        assert!(locale
            .injected_switch_message("生产账号A")
            .contains("生产账号A"));
        assert!(locale_by_code("de").is_none());
    }
}

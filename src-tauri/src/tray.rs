use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{TrayIcon, TrayIconBuilder, TrayIconEvent},
    webview::WebviewWindowBuilder,
    AppHandle, Manager,
};

/// 初始化系统托盘
pub fn init(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    // 加载并缩放图标
    let icon_bytes = include_bytes!("../icons/app-icon-squircle.png");
    let base_img =
        image::load_from_memory(icon_bytes).map_err(|e| format!("加载图标失败: {}", e))?;

    let target_size = 128;
    let content_size = 105;
    let padding = (target_size - content_size) / 2;

    let scaled_content = base_img.resize(
        content_size,
        content_size,
        image::imageops::FilterType::Lanczos3,
    );
    let mut final_img = image::RgbaImage::new(target_size, target_size);

    image::imageops::overlay(
        &mut final_img,
        &scaled_content,
        padding as i64,
        padding as i64,
    );

    let (width, height) = final_img.dimensions();
    let icon = Image::new_owned(final_img.into_raw(), width, height);

    // Windows 右键需要真正挂载 native menu；仅监听 TrayIconEvent 会把右键
    // 也当成 popup 点击，系统不会自动生成完整托盘菜单。
    let menu = build_native_menu(app)?;

    let _tray = TrayIconBuilder::with_id("main")
        .icon(icon)
        .icon_as_template(false)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray-show-main" => show_main_window_from_cmd(app),
            #[cfg(target_os = "linux")]
            "graphics-default" => crate::graphics::select_from_tray(app, false),
            #[cfg(target_os = "linux")]
            "graphics-compatibility" => crate::graphics::select_from_tray(app, true),
            "tray-next-account" => {
                let app_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app_handle.state::<crate::AppState>();
                    let call_handle = app_handle.clone();
                    if let Err(error) =
                        crate::switch_to_next_account_internal(state, call_handle).await
                    {
                        eprintln!("[Tray] 切换下一个账号失败: {}", error);
                    }
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray: &TrayIcon, event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button_state: tauri::tray::MouseButtonState::Up,
                button: tauri::tray::MouseButton::Left,
                position,
                ..
            } = event
            {
                // 左键 → 弹出 popup；右键交给 native menu（Windows 修复）。
                toggle_popup(tray.app_handle(), position);
            }
        })
        .build(app)?;

    println!("[Tray] 系统托盘已启动");
    Ok(())
}

fn build_native_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let show_main = MenuItem::with_id(
        app,
        "tray-show-main",
        crate::i18n::tray_show_main(),
        true,
        None::<&str>,
    )?;
    let next_account = MenuItem::with_id(
        app,
        "tray-next-account",
        crate::i18n::tray_next_account(),
        true,
        None::<&str>,
    )?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = PredefinedMenuItem::quit(app, Some(crate::i18n::tray_quit()))?;
    let menu = Menu::with_items(app, &[&show_main, &next_account])?;
    // WebKit 黑屏时仍能使用系统菜单。外部启动器已指定渲染方式时不覆盖。
    #[cfg(target_os = "linux")]
    if crate::graphics::can_select_renderer() {
        let labels = crate::i18n::graphics();
        let normal = MenuItem::with_id(app, "graphics-default", labels.normal, true, None::<&str>)?;
        let compat = MenuItem::with_id(app, "graphics-compatibility", labels.compat, true, None::<&str>)?;
        menu.append(&tauri::menu::Submenu::with_items(app, labels.menu, true, &[&normal, &compat])?)?;
    }
    menu.append_items(&[&separator, &quit])?;
    Ok(menu)
}

pub fn update_tray_native_menu(app: &AppHandle) -> tauri::Result<()> {
    if let Some(tray) = app.tray_by_id("main") {
        tray.set_menu(Some(build_native_menu(app)?))?;
    }
    Ok(())
}

/// 显示/隐藏 tray popup 窗口
fn toggle_popup(app: &AppHandle, position: tauri::PhysicalPosition<f64>) {
    let label = "tray-popup";

    // 如果已存在，切换显示/隐藏
    if let Some(win) = app.get_webview_window(label) {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
            return;
        }
        // 重新定位并显示
        if let Err(error) = position_popup(&win, position) {
            eprintln!("[Tray] Position failed: {}", error);
            return;
        }
        let _ = win.show();
        let _ = win.set_focus();
        return;
    }

    // 首次创建
    let popup_width = 380.0;
    let popup_height = 410.0;

    let url = tauri::WebviewUrl::App("index.html".into());

    match WebviewWindowBuilder::new(app, label, url)
        .title(crate::i18n::APP_NAME)
        .inner_size(popup_width, popup_height)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .build()
    {
        Ok(win) => {
            // 监听焦点丢失 → 自动隐藏
            let win_clone = win.clone();
            win.on_window_event(move |event| {
                if let tauri::WindowEvent::Focused(false) = event {
                    let _ = win_clone.hide();
                }
            });

            if let Err(error) = position_popup(&win, position) {
                eprintln!("[Tray] Position failed: {}", error);
                return;
            }
            let _ = win.show();
            let _ = win.set_focus();
        }
        Err(e) => eprintln!("[Tray] 创建 popup 窗口失败: {}", e),
    }
}

/// Use the clicked monitor's physical work area, including its taskbar and DPI.
fn position_popup(
    win: &tauri::WebviewWindow,
    tray_pos: tauri::PhysicalPosition<f64>,
) -> Result<(), String> {
    let monitor = match win
        .monitor_from_point(tray_pos.x, tray_pos.y)
        .map_err(|e| e.to_string())?
    {
        Some(monitor) => monitor,
        None => match win.current_monitor().map_err(|e| e.to_string())? {
            Some(monitor) => monitor,
            None => win
                .primary_monitor()
                .map_err(|e| e.to_string())?
                .ok_or("No monitor available for tray popup")?,
        },
    };
    let area = monitor.work_area();
    let rect = crate::tray_position::place(
        (tray_pos.x, tray_pos.y),
        (area.position.x, area.position.y),
        (area.size.width, area.size.height),
        monitor.scale_factor(),
    )
    .ok_or("Invalid tray monitor work area")?;
    win.set_position(tauri::PhysicalPosition::new(rect.x, rect.y))
        .map_err(|e| e.to_string())?;
    win.set_size(tauri::PhysicalSize::new(rect.width, rect.height))
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        #[cfg(target_os = "macos")]
        app.set_activation_policy(tauri::ActivationPolicy::Regular)
            .unwrap_or(());
    }
}

/// 供 Tauri command 调用的入口
pub fn show_main_window_from_cmd(app: &AppHandle) {
    show_main_window(app);
    // 同时隐藏 popup
    if let Some(popup) = app.get_webview_window("tray-popup") {
        let _ = popup.hide();
    }
}

/// 更新托盘 tooltip（不再需要完整菜单）
///
/// **关键**：`tray.set_tooltip` 是 Tauri/Cocoa GUI API，内部走 mpmc channel
/// 等主线程在 NSApplication runloop 处理。如果调用时**还持有 store.lock()**，
/// 而主线程刚好在执行 UI 的 `get_accounts`（也要拿同一把 store lock），就死锁：
///   - tokio worker: 持 store.lock() → 调 set_tooltip → 等主线程
///   - 主线程: 在 get_accounts → 等 store.lock()
/// 修法：tooltip 构建放在内层 block 让 guard 在 set_tooltip 前 drop。
pub fn update_tray_menu(app: &AppHandle) {
    let state = app.state::<crate::AppState>();
    let tooltip = {
        let store = match state.store.lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        if let Some(current_id) = &store.current {
            if let Some(acc) = store.accounts.get(current_id) {
                acc.cached_quota
                    .as_ref()
                    .map(|q| {
                        crate::i18n::tray_tooltip_account(
                            &acc.name,
                            q.five_hour_left,
                            q.weekly_left,
                        )
                    })
                    .unwrap_or_else(|| format!("{} - {}", crate::i18n::APP_NAME, acc.name))
            } else {
                crate::i18n::tray_tooltip_default()
            }
        } else {
            crate::i18n::tray_tooltip_logged_out()
        }
        // store guard 在 block 结束（这一行）时 drop，set_tooltip 在外面跑
    };

    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(&tooltip));
    }
}

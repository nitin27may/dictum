pub mod audio;
pub mod commands;
pub mod flow;
pub mod hotkey;
pub mod injection;
pub mod keywords;
pub mod speech_stream;

use audio::capture::AudioCapture;
use commands::{
    audio_commands::{
        check_microphone_permission, get_audio_devices, request_microphone_permission,
        start_recording, stop_recording,
    },
    injection_commands::{check_accessibility_permission, inject_text},
    settings_commands::{
        get_current_hotkey, get_platform, register_hotkey, set_api_config, set_audio_device,
        set_general_config,
        unregister_hotkeys,
    },
};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};
use tokio::sync::Mutex;

pub const DEFAULT_HOTKEY: &str = "Alt+Space";
pub const DEFAULT_MAX_RECORD_SECS: u64 = 180;

pub struct AppState {
    pub audio_capture: Arc<Mutex<AudioCapture>>,
    pub current_hotkey: Arc<Mutex<String>>,
    /// True while hotkey is held down (re-entrancy guard)
    pub is_recording: Arc<Mutex<bool>>,
    /// When the hotkey was pressed (for minimum hold check)
    pub pressed_at: Arc<Mutex<Option<Instant>>>,
    /// API config pushed from JS on startup / settings change
    pub api_config: Arc<Mutex<serde_json::Value>>,
    /// Max duration for a single recording before auto-stop.
    pub max_record_secs: Arc<Mutex<u64>>,
    /// True while replaying a consumed keypress — prevents the replayed
    /// CGEvent from retriggering the global shortcut handler.
    pub is_replaying: Arc<AtomicBool>,
    /// In-flight live transcription (Azure Speech streaming) for the current recording.
    pub live_session: Arc<Mutex<Option<tauri::async_runtime::JoinHandle<anyhow::Result<String>>>>>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            audio_capture: Arc::new(Mutex::new(AudioCapture::new(None))),
            current_hotkey: Arc::new(Mutex::new(DEFAULT_HOTKEY.to_string())),
            is_recording: Arc::new(Mutex::new(false)),
            pressed_at: Arc::new(Mutex::new(None)),
            api_config: Arc::new(Mutex::new(serde_json::json!({
                "provider": "openai",
                "openai": { "whisperModel": "whisper-1" },
                "azure": {}
            }))),
            max_record_secs: Arc::new(Mutex::new(DEFAULT_MAX_RECORD_SECS)),
            is_replaying: Arc::new(AtomicBool::new(false)),
            live_session: Arc::new(Mutex::new(None)),
        }
    }
}

impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            audio_capture: Arc::clone(&self.audio_capture),
            current_hotkey: Arc::clone(&self.current_hotkey),
            is_recording: Arc::clone(&self.is_recording),
            pressed_at: Arc::clone(&self.pressed_at),
            api_config: Arc::clone(&self.api_config),
            max_record_secs: Arc::clone(&self.max_record_secs),
            is_replaying: Arc::clone(&self.is_replaying),
            live_session: Arc::clone(&self.live_session),
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Hide from Dock and App Switcher on macOS — tray-only app
    #[cfg(target_os = "macos")]
    {
        use objc::runtime::Object;
        use objc::{msg_send, sel, sel_impl};
        unsafe {
            let ns_app: *mut Object =
                msg_send![objc::class!(NSApplication), sharedApplication];
            // NSApplicationActivationPolicyAccessory = 1 (no Dock icon, no menu bar)
            let _: () = msg_send![ns_app, setActivationPolicy: 1i64];
        }
    }

    tauri::Builder::default()
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Debug)
                // Network/windowing crates log every frame at trace/debug level.
                .level_for("tungstenite", log::LevelFilter::Warn)
                .level_for("tokio_tungstenite", log::LevelFilter::Warn)
                .level_for("reqwest", log::LevelFilter::Info)
                .level_for("hyper_util", log::LevelFilter::Info)
                .level_for("tao", log::LevelFilter::Info)
                .max_file_size(5_000_000)
                .build(),
        )
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            start_recording,
            stop_recording,
            get_audio_devices,
            inject_text,
            check_accessibility_permission,
            check_microphone_permission,
            request_microphone_permission,
            register_hotkey,
            unregister_hotkeys,
            get_platform,
            get_current_hotkey,
            set_api_config,
            set_general_config,
            set_audio_device,
        ])
        .setup(|app| {
            setup_tray(app)?;
            position_overlay(app)?;
            #[cfg(target_os = "macos")]
            log::info!(
                "Dictum {} — Accessibility trusted: {}",
                app.package_info().version,
                injection::macos::is_accessibility_trusted()
            );
            // Register default hotkey on main thread (macOS requirement)
            hotkey::register_hotkey(&app.handle(), DEFAULT_HOTKEY)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Failed to run Dictum");
}

fn setup_tray(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let settings_item = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
    let separator = tauri::menu::PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Dictum", true, None::<&str>)?;

    let menu = Menu::with_items(app, &[&settings_item, &separator, &quit_item])?;

    TrayIconBuilder::with_id("dictum-tray")
        .menu(&menu)
        .icon(app.default_window_icon().unwrap().clone())
        .tooltip("Dictum — Hold Alt+Space to transcribe")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "settings" => show_settings_window(app),
            "quit" => {
                log::info!("Quit requested from tray");
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_settings_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

fn position_overlay(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(window) = app.get_webview_window("overlay") {
        if let Ok(Some(monitor)) = window.primary_monitor() {
            let size = monitor.size();
            let scale = monitor.scale_factor();
            let logical_width = size.width as f64 / scale;
            let logical_height = size.height as f64 / scale;

            let overlay_width = 520.0_f64;
            let overlay_height = 160.0_f64;
            // 68px above screen bottom clears the Dock on most Macs
            let bottom_margin = 68.0_f64;

            let x = (logical_width / 2.0) - (overlay_width / 2.0);
            let y = logical_height - overlay_height - bottom_margin;

            log::info!(
                "Overlay position: x={:.0} y={:.0} (logical), monitor {}x{} @{}x",
                x, y, logical_width, logical_height, scale
            );

            window.set_position(tauri::PhysicalPosition {
                x: (x * scale) as i32,
                y: (y * scale) as i32,
            })?;
        } else {
            log::warn!("position_overlay: could not get primary monitor");
        }

        window.set_ignore_cursor_events(true)?;
        pin_overlay_above_everything(&window);

        // Show the overlay. focus:false in tauri.conf.json prevents it from becoming
        // key after the initial startup (first show may grab focus briefly but
        // the user's next click on their target app returns focus there).
        window.show()?;
        log::info!("Overlay window shown (click-through, always-on-top)");
    }
    Ok(())
}

/// Keeps the recording pill visible above everything: on every Space, over
/// full-screen apps, and above other floating panels. Tauri's `alwaysOnTop`
/// alone only uses NSFloatingWindowLevel on the Space the window was created on.
#[cfg(target_os = "macos")]
fn pin_overlay_above_everything(window: &tauri::WebviewWindow) {
    use objc::runtime::Object;
    use objc::{msg_send, sel, sel_impl};

    // NSWindowCollectionBehavior flags
    const CAN_JOIN_ALL_SPACES: u64 = 1 << 0;
    const STATIONARY: u64 = 1 << 4;
    const IGNORES_CYCLE: u64 = 1 << 6;
    const FULL_SCREEN_AUXILIARY: u64 = 1 << 8;
    // NSStatusWindowLevel — above floating panels, below system menus/alerts
    const STATUS_WINDOW_LEVEL: i64 = 25;

    match window.ns_window() {
        Ok(ns_window) => unsafe {
            let ns_window = ns_window as *mut Object;
            let _: () = msg_send![ns_window, setLevel: STATUS_WINDOW_LEVEL];
            let _: () = msg_send![
                ns_window,
                setCollectionBehavior: CAN_JOIN_ALL_SPACES | STATIONARY | IGNORES_CYCLE | FULL_SCREEN_AUXILIARY
            ];
        },
        Err(e) => log::error!("Failed to get overlay NSWindow: {}", e),
    }
}

#[cfg(not(target_os = "macos"))]
fn pin_overlay_above_everything(window: &tauri::WebviewWindow) {
    let _ = window.set_visible_on_all_workspaces(true);
}

fn show_settings_window(app: &AppHandle) {
    // On macOS, LSUIElement apps don't activate automatically on window.show().
    // Must call NSApp.activateIgnoringOtherApps(true) first.
    #[cfg(target_os = "macos")]
    {
        use objc::runtime::Object;
        use objc::{msg_send, sel, sel_impl};
        unsafe {
            let ns_app: *mut Object =
                msg_send![objc::class!(NSApplication), sharedApplication];
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: true];
        }
    }

    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

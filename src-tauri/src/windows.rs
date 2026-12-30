use crate::{
    geometry::{work_area_insets, HitRegion},
    session::SessionStore,
};
use block2::RcBlock;
use objc2::{rc::Retained, runtime::ProtocolObject, MainThreadMarker};
use objc2_app_kit::NSApplicationDidBecomeActiveNotification;
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol, NSOperationQueue};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, RwLock,
    },
    time::Duration,
};
use tauri::{
    AppHandle, Emitter, Listener, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};

pub const COMMANDS: &[&str] = &[
    "apply_main_window_position",
    "close_about_window",
    "close_login_devices_window",
    "close_login_window",
    "close_oss_notice_window",
    "close_panel_window",
    "close_update_window",
    "ensure_main_taskbar_icon",
    "exit_app",
    "finish_main_window_monitor_switch",
    "get_app_update_detail",
    "get_latest_app_version",
    "get_login_devices_snapshot",
    "get_main_desktop_safe_area",
    "get_main_display_monitor",
    "get_main_taskbar_insets",
    "get_maintenance_notice_payload",
    "has_maintenance_notice",
    "hide_main_after_maintenance_notice_ready",
    "hide_toast_overlay",
    "is_force_update_locked",
    "open_about_window",
    "open_login_devices_window",
    "open_login_window",
    "open_maintenance_notice",
    "open_oss_notice_window",
    "open_panel_window",
    "open_update_window",
    "popup_main_dock_context_menu",
    "raise_panel_window_above_pets",
    "resize_login_window_to_content",
    "restart_desktop_app",
    "set_latest_app_version",
    "set_main_force_cursor_ignore",
    "set_main_hit_region",
    "set_main_pet_sleeping",
    "set_main_skip_taskbar",
    "set_main_swallow_mouse",
    "set_main_window_content_bounds",
    "set_main_window_fullscreen_shell",
    "set_main_window_monitor_bounds",
    "set_native_input_cursor",
    "set_overlay_cursor",
    "set_panel_window_collapsed",
    "should_close_panel_on_toggle",
    "show_toast_overlay",
    "sync_aux_windows_to_main_monitor",
    "sync_main_window_to_current_monitor",
    "sync_native_menu",
    "login_window_ready",
];

#[derive(Default)]
pub struct WindowState {
    hit: RwLock<HitState>,
    /// Click-through state last applied to the main window. Only the main thread
    /// writes it; the cursor poll reads it to skip redundant syncs.
    cursor_ignored: AtomicBool,
    /// Desired Dock-hidden state from `set_main_skip_taskbar` / `ensure_main_taskbar_icon`.
    skip_taskbar: AtomicBool,
    pet_sleeping: AtomicBool,
    update: Mutex<Value>,
    latest_app_version: Mutex<Option<String>>,
    login_devices: Mutex<Option<Value>>,
    maintenance: Mutex<Option<Value>>,
    panel_collapsed: Mutex<bool>,
    pending_login: Mutex<Option<Value>>,
    login_ready: AtomicBool,
    auxiliary: RwLock<BTreeMap<String, HitRegion>>,
    main_geometry: RwLock<MainGeometry>,
    stop: AtomicBool,
}

#[derive(Default)]
struct MainGeometry {
    left: f64,
    top: f64,
    scale: f64,
}

/// `regions` are the padded visual regions (own pet, room cats, toasts) and
/// `input_regions` the exact interactive areas, with room cats tagged by
/// `member_id`. Windows covers the latter with native input child windows; macOS
/// has none, so the main window itself captures clicks there. Drag-time updates
/// omit `input_regions`, so the last reported set is kept until it changes.
#[derive(Default)]
struct HitState {
    regions: Vec<HitRegion>,
    input_regions: Vec<HitRegion>,
    has_input_regions: bool,
    window_passthrough: bool,
    chest_only_input: bool,
    swallow: bool,
    monitor_switch_ignore: bool,
}

impl HitState {
    fn apply(&mut self, update: HitUpdate) {
        self.regions = update.regions;
        if update.update_native_input {
            self.input_regions = update.input_regions;
            self.has_input_regions = true;
        }
        self.window_passthrough = update.window_passthrough;
        self.chest_only_input = update.chest_only_input;
    }

    fn resolve_member(&self, x: f64, y: f64) -> Option<u64> {
        if self.monitor_switch_ignore || self.window_passthrough || self.chest_only_input {
            return None;
        }
        // The own pet's controls stack above the room cats and win any overlap.
        if self
            .input_regions
            .iter()
            .any(|r| r.member_id.is_none() && r.contains(x, y))
        {
            return None;
        }
        self.input_regions
            .iter()
            .rev()
            .find(|r| r.member_id.is_some() && r.contains(x, y))
            .and_then(|r| r.member_id)
    }

    fn should_ignore_cursor(&self, x: f64, y: f64) -> bool {
        if self.monitor_switch_ignore {
            return true;
        }
        if self.swallow {
            return false;
        }
        if self.window_passthrough {
            return true;
        }
        let regions = if self.chest_only_input || self.has_input_regions {
            &self.input_regions
        } else {
            &self.regions
        };
        !regions.iter().any(|r| r.contains(x, y))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HitUpdate {
    regions: Vec<HitRegion>,
    #[serde(default)]
    input_regions: Vec<HitRegion>,
    #[serde(default)]
    update_native_input: bool,
    #[serde(default)]
    window_passthrough: bool,
    #[serde(default)]
    chest_only_input: bool,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn main_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    app.get_webview_window("main")
        .ok_or_else(|| "Main window is unavailable".into())
}

fn initialize(app: &AppHandle, label: &str) -> Result<String, String> {
    let script = app.state::<SessionStore>().initialization_script()?;
    let mut initialization = format!(
        "{}\n{script}\n{}\n{}",
        crate::profile::Region::from_app(app).initialization_script(),
        include_str!("../../scripts/mac-websocket.js"),
        include_str!("../../scripts/mac-platform.js")
    );
    initialization.push_str(include_str!("../../node_modules/markdown-it/dist/browser/markdown-it.umd.min.js"));
    initialization.push_str(";\n");
    initialization.push_str(include_str!("../../scripts/mac-updater.js"));
    if label == "main" && cfg!(debug_assertions) && std::env::args().any(|arg| arg == "--self-test")
    {
        initialization.push_str(include_str!("../../scripts/runtime-smoke.js"));
    }
    Ok(initialization)
}

fn refresh_geometry(app: &AppHandle, label: &str) -> Result<(), String> {
    let window = app
        .get_webview_window(label)
        .ok_or("Window geometry unavailable")?;
    let scale = window.scale_factor().map_err(err)?;
    let pos = window.inner_position().map_err(err)?;
    let state = app.state::<WindowState>();
    if label == "main" {
        *state.main_geometry.write().map_err(err)? = MainGeometry {
            left: pos.x as f64 / scale,
            top: pos.y as f64 / scale,
            scale,
        };
    } else if label != "toast" {
        let pos = window.outer_position().map_err(err)?;
        let size = window.outer_size().map_err(err)?;
        state.auxiliary.write().map_err(err)?.insert(
            label.to_string(),
            HitRegion {
                left: pos.x as f64 / scale,
                top: pos.y as f64 / scale,
                width: size.width as f64 / scale,
                height: size.height as f64 / scale,
                member_id: None,
            },
        );
    }
    Ok(())
}

fn build_window(
    app: &AppHandle,
    label: &str,
    route: &str,
    size: (f64, f64),
    focus: bool,
) -> Result<WebviewWindow, String> {
    let window = WebviewWindowBuilder::new(
        app,
        label,
        WebviewUrl::App(format!("index.html#{route}").into()),
    )
    .title(crate::profile::Region::from_app(app).name())
    .initialization_script(initialize(app, label)?)
    .on_page_load(|window, payload| {
        if matches!(payload.event(), tauri::webview::PageLoadEvent::Started) {
            crate::socket::close_window(window.app_handle(), window.label());
        }
    })
    .inner_size(size.0, size.1)
    .transparent(true)
    .decorations(false)
    .shadow(false)
    .resizable(label == "panel")
    .maximizable(false)
    .visible(false)
    .focused(focus)
    .focusable(focus)
    .always_on_top(true)
    .disable_drag_drop_handler()
    .build()
    .map_err(err)?;
    window.set_visible_on_all_workspaces(true).map_err(err)?;
    if label == "panel" {
        window
            .set_min_size(Some(LogicalSize::new(1100., 760.)))
            .map_err(err)?;
    }
    window.on_window_event({
        let app = app.clone();
        let label = label.to_string();
        move |event| {
            if matches!(event, tauri::WindowEvent::Destroyed) {
                crate::socket::close_window(&app, &label);
            }
            if matches!(
                event,
                tauri::WindowEvent::Moved(_)
                    | tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::ScaleFactorChanged { .. }
            ) {
                let tracked = label == "main"
                    || app
                        .state::<WindowState>()
                        .auxiliary
                        .read()
                        .is_ok_and(|windows| windows.contains_key(&label));
                if tracked {
                    if let Err(error) = refresh_geometry(&app, &label) {
                        eprintln!("Could not refresh {label} geometry: {error}");
                    }
                }
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if let Ok(mut windows) = app.state::<WindowState>().auxiliary.write() {
                    windows.remove(&label);
                }
                if let Some(w) = app.get_webview_window(&label) {
                    if let Err(error) = w.hide() {
                        eprintln!("Could not hide {label}: {error}");
                    }
                }
                if label == "panel" {
                    if let Err(error) = app.emit("cat-panel-window-closed", ()) {
                        eprintln!("Panel close event failed: {error}");
                    }
                }
                if label == "login" {
                    if let Err(error) = app.emit("cat-login-overlay", json!({"open":false})) {
                        eprintln!("Login close event failed: {error}");
                    }
                }
                if label == "login-devices" {
                    if let Ok(mut snapshot) = app.state::<WindowState>().login_devices.lock() {
                        *snapshot = None;
                    }
                }
            }
        }
    });
    Ok(window)
}

fn show_aux(
    app: &AppHandle,
    label: &str,
    route: &str,
    size: (f64, f64),
) -> Result<(WebviewWindow, bool), String> {
    let existing = app.get_webview_window(label);
    let existed = existing.is_some();
    let window = match existing {
        Some(w) => w,
        None => build_window(app, label, route, size, true)?,
    };
    center_on_main(app, &window)?;
    window.show().map_err(err)?;
    window.set_focus().map_err(err)?;
    refresh_geometry(app, label)?;
    Ok((window, existed))
}

fn center_on_main(app: &AppHandle, window: &WebviewWindow) -> Result<(), String> {
    let main = main_window(app)?;
    let monitor = main
        .current_monitor()
        .map_err(err)?
        .or(main.primary_monitor().map_err(err)?)
        .ok_or("No display is available")?;
    let size = window
        .outer_size()
        .map_err(err)?
        .to_logical::<f64>(window.scale_factor().map_err(err)?);
    let work = monitor.work_area();
    let scale = monitor.scale_factor();
    window
        .set_position(LogicalPosition::new(
            work.position.x as f64 / scale + (work.size.width as f64 / scale - size.width) / 2.,
            work.position.y as f64 / scale + (work.size.height as f64 / scale - size.height) / 2.,
        ))
        .map_err(err)
}

fn fullscreen_shell(app: &AppHandle) -> Result<(), String> {
    let w = main_window(app)?;
    let monitor = w
        .current_monitor()
        .map_err(err)?
        .or(w.primary_monitor().map_err(err)?)
        .ok_or("No display is available")?;
    w.set_position(*monitor.position()).map_err(err)?;
    w.set_size(*monitor.size()).map_err(err)?;
    Ok(())
}

fn fit_shell_to_target(window: &WebviewWindow, bounds: &Value) -> Result<(), String> {
    let x = number(bounds, "x")?;
    let y = number(bounds, "y")?;
    let width = number(bounds, "width")?;
    let height = number(bounds, "height")?;
    if width <= 0. || height <= 0. {
        return Err("Monitor dimensions must be positive".into());
    }
    let target = window
        .available_monitors()
        .map_err(err)?
        .into_iter()
        .find(|monitor| {
            f64::from(monitor.position().x) == x
                && f64::from(monitor.position().y) == y
                && f64::from(monitor.size().width) == width
                && f64::from(monitor.size().height) == height
        })
        .ok_or("Selected display is no longer available")?;
    // Tao converts physical window positions using the current screen's scale.
    // The indicated target can have a different scale while the move is pending.
    let scale = target.scale_factor();
    window
        .set_position(LogicalPosition::new(x / scale, y / scale))
        .map_err(err)?;
    window
        .set_size(LogicalSize::new(width / scale, height / scale))
        .map_err(err)
}

fn safe_area(app: &AppHandle) -> Result<Value, String> {
    let w = main_window(app)?;
    let m = w
        .current_monitor()
        .map_err(err)?
        .ok_or("No current display")?;
    let p = m.position();
    let s = m.size();
    let a = m.work_area();
    let insets = work_area_insets(
        (p.x as f64, p.y as f64, s.width as f64, s.height as f64),
        (
            a.position.x as f64,
            a.position.y as f64,
            a.size.width as f64,
            a.size.height as f64,
        ),
        m.scale_factor(),
    );
    Ok(
        json!({"insets": insets, "autoHideEdge": null, "foregroundFullscreen": foreground_fullscreen(app)?}),
    )
}

// Other applications' window content is never inspected. macOS supplies the
// current Space's fullscreen presentation state through the application's menu.
fn foreground_fullscreen(_app: &AppHandle) -> Result<bool, String> {
    use objc2_app_kit::{NSApplication, NSApplicationPresentationOptions};
    let mtm =
        objc2::MainThreadMarker::new().ok_or("Screen state must be read on the main thread")?;
    Ok(NSApplication::sharedApplication(mtm)
        .currentSystemPresentationOptions()
        .contains(NSApplicationPresentationOptions::FullScreen))
}

fn payload(args: &Value) -> &Value {
    args.get("payload").unwrap_or(args)
}
fn number(args: &Value, name: &str) -> Result<f64, String> {
    args.get(name)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("Invalid {name}"))
}

fn close(app: &AppHandle, label: &str) -> Result<Value, String> {
    app.state::<WindowState>()
        .auxiliary
        .write()
        .map_err(err)?
        .remove(label);
    if let Some(w) = app.get_webview_window(label) {
        w.hide().map_err(err)?;
    }
    if label == "panel" {
        app.emit("cat-panel-window-closed", ()).map_err(err)?;
    }
    if label == "login" {
        app.emit("cat-login-overlay", json!({"open": false}))
            .map_err(err)?;
    }
    if label == "login-devices" {
        *app.state::<WindowState>().login_devices.lock().map_err(err)? = None;
    }
    Ok(Value::Null)
}

fn normalize_latest_version(args: &Value) -> Result<Option<String>, String> {
    match args.get("version") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err("Latest app version must be a string or null".into()),
    }
}

struct DockActivationObserver {
    center: Retained<NSNotificationCenter>,
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl Drop for DockActivationObserver {
    fn drop(&mut self) {
        unsafe { self.center.removeObserver(self.observer.as_ref()) };
    }
}

thread_local! {
    static DOCK_OBSERVER: RefCell<Option<DockActivationObserver>> = const { RefCell::new(None) };
}

fn install_dock_activation_observer(app: &AppHandle) -> Result<(), String> {
    MainThreadMarker::new().ok_or("Dock observer must start on the main thread")?;
    if DOCK_OBSERVER.with(|slot| slot.borrow().is_some()) {
        return Ok(());
    }
    let center = NSNotificationCenter::defaultCenter();
    let handle = app.clone();
    let handler = RcBlock::new(move |_: NonNull<NSNotification>| {
        reapply_hidden_dock(&handle);
    });
    let observer = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidBecomeActiveNotification),
            None,
            Some(&NSOperationQueue::mainQueue()),
            &handler,
        )
    };
    DOCK_OBSERVER.with(|slot| {
        *slot.borrow_mut() = Some(DockActivationObserver { center, observer });
    });
    Ok(())
}

pub fn shutdown() {
    if MainThreadMarker::new().is_some() {
        DOCK_OBSERVER.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

fn activation_policy_for_skip_taskbar(skip: bool) -> tauri::ActivationPolicy {
    if skip {
        tauri::ActivationPolicy::Accessory
    } else {
        tauri::ActivationPolicy::Regular
    }
}

fn ns_activation_policy_for_skip_taskbar(skip: bool) -> objc2_app_kit::NSApplicationActivationPolicy {
    if skip {
        objc2_app_kit::NSApplicationActivationPolicy::Accessory
    } else {
        objc2_app_kit::NSApplicationActivationPolicy::Regular
    }
}

fn dock_policy_needs_sync(
    current: objc2_app_kit::NSApplicationActivationPolicy,
    skip: bool,
) -> bool {
    current != ns_activation_policy_for_skip_taskbar(skip)
}

/// Synchronizes macOS's `NSApplication` activation policy with `WindowState::skip_taskbar`.
/// Uses `ActivationPolicy::Accessory` / `Regular` instead of Tao's `set_dock_visibility`
/// (which calls deprecated `TransformProcessType` and silently drops hides within 1 s of a show).
/// Must run on the main thread.
pub fn sync_dock_visibility(app: &AppHandle) -> Result<(), String> {
    let mtm = objc2::MainThreadMarker::new()
        .ok_or("Dock visibility must be updated on the main thread")?;
    let skip = app.state::<WindowState>().skip_taskbar.load(Ordering::Acquire);
    let current = objc2_app_kit::NSApplication::sharedApplication(mtm).activationPolicy();
    if dock_policy_needs_sync(current, skip) {
        app.set_activation_policy(activation_policy_for_skip_taskbar(skip))
            .map_err(err)?;
    }
    Ok(())
}

/// Re-applies `ActivationPolicy::Accessory` when macOS LaunchServices promotes a
/// Dock-hidden app back to `Foreground` (e.g., on OAuth URL callback or Spotlight/Finder reopen).
pub fn reapply_hidden_dock(app: &AppHandle) {
    if !app.state::<WindowState>().skip_taskbar.load(Ordering::Acquire) {
        return;
    }
    if let Err(error) = sync_dock_visibility(app) {
        eprintln!("Could not restore hidden Dock state: {error}");
    }
}

fn apply_dock_visibility(app: &AppHandle, skip: bool) -> Result<(), String> {
    app.state::<WindowState>()
        .skip_taskbar
        .store(skip, Ordering::Release);
    sync_dock_visibility(app)
}

/// Applies the main window's click-through state. Only the main thread calls
/// this, with no hit-state lock held across the window call; the cursor poll only
/// schedules `sync_cursor_ignore`, so the window and `cursor_ignored` never drift.
fn apply_cursor_ignore(app: &AppHandle, ignored: bool) -> Result<(), String> {
    let state = app.state::<WindowState>();
    if state.cursor_ignored.load(Ordering::Acquire) == ignored {
        return Ok(());
    }
    main_window(app)?
        .set_ignore_cursor_events(ignored)
        .map_err(err)?;
    state.cursor_ignored.store(ignored, Ordering::Release);
    Ok(())
}

/// Cursor position in main-window CSS pixels.
fn cursor_position_in_main_window(window: &WebviewWindow) -> Result<(f64, f64), String> {
    let scale = window.scale_factor().map_err(err)?;
    let origin = window.inner_position().map_err(err)?;
    let cursor = window.cursor_position().map_err(err)?;
    let primary_scale = window
        .primary_monitor()
        .map_err(err)?
        .ok_or("No primary display")?
        .scale_factor();
    Ok((
        cursor.x / primary_scale - origin.x as f64 / scale,
        cursor.y / primary_scale - origin.y as f64 / scale,
    ))
}

/// Recomputes click-through from the current hit regions and cursor position.
/// Must run on the main thread.
fn sync_cursor_ignore(app: &AppHandle) -> Result<(), String> {
    let (x, y) = cursor_position_in_main_window(&main_window(app)?)?;
    let state = app.state::<WindowState>();
    let ignored = state.hit.read().map_err(err)?.should_ignore_cursor(x, y);
    apply_cursor_ignore(app, ignored)
}

pub fn dispatch(
    app: &AppHandle,
    label: &str,
    command: &str,
    args: &Value,
) -> Result<Value, String> {
    let state = app.state::<WindowState>();
    match command {
        "open_about_window" => {
            let (w, existed) = show_aux(app, "about", "/about", (680., 700.))?;
            if existed {
                w.emit("about-open", ()).map_err(err)?;
            }
        }
        "open_oss_notice_window" => {
            let (w, existed) = show_aux(app, "oss-notice", "/oss-notice", (780., 680.))?;
            if existed {
                w.emit("oss-notice-open", ()).map_err(err)?;
            }
        }
        "open_login_window" => {
            let intent = args
                .get("intent")
                .and_then(Value::as_str)
                .unwrap_or("login");
            if !["login", "show"].contains(&intent) {
                return Err("Unknown login intent".into());
            }
            *state.pending_login.lock().map_err(err)? =
                Some(json!({"intent":intent,"compact":args.get("compact")}));
            let (w, _) = show_aux(app, "login", "/login", (600., 660.))?;
            app.emit("cat-login-overlay", json!({"open": true}))
                .map_err(err)?;
            if state.login_ready.load(Ordering::Acquire) {
                if let Some(pending) = state.pending_login.lock().map_err(err)?.take() {
                    w.emit("login-modal-open", pending).map_err(err)?;
                }
            }
        }
        "login_window_ready" => {
            if label != "login" {
                return Err("Login readiness requires the login window".into());
            }
            state.login_ready.store(true, Ordering::Release);
            if let Some(pending) = state.pending_login.lock().map_err(err)?.take() {
                app.get_webview_window("login")
                    .ok_or("Login window is unavailable")?
                    .emit("login-modal-open", pending)
                    .map_err(err)?;
            }
        }
        "open_panel_window" => {
            let tab = payload(args)
                .get("tab")
                .and_then(Value::as_str)
                .unwrap_or("bag");
            if !["bag", "atlas", "exchange", "room", "setting"].contains(&tab) {
                return Err("Unknown panel tab".into());
            }
            let (w, existed) = show_aux(app, "panel", &format!("/panel?tab={tab}"), (1100., 760.))?;
            if existed {
                w.emit("panel-open-tab", tab).map_err(err)?;
            }
        }
        "open_update_window" => {
            *state.update.lock().map_err(err)? = args.get("detail").cloned().unwrap_or(Value::Null);
            let (w, _) = show_aux(app, "update", "/update", (600., 500.))?;
            w.emit("update-modal-open", ()).map_err(err)?;
            w.emit(
                "cat-app-update-available",
                args.get("detail").cloned().unwrap_or(Value::Null),
            )
            .map_err(err)?;
        }
        "open_maintenance_notice" => {
            let notice = args.get("payload").cloned().filter(|v| !v.is_null());
            *state.maintenance.lock().map_err(err)? = Some(notice.clone().unwrap_or(Value::Null));
            let (w, _) = show_aux(app, "update", "/update", (600., 500.))?;
            w.emit("maintenance-notice-open", notice).map_err(err)?;
        }
        "open_login_devices_window" => {
            let snapshot = payload(args);
            if !snapshot.is_object() {
                return Err("Login devices payload must be an object".into());
            }
            *state.login_devices.lock().map_err(err)? = Some(snapshot.clone());
            let (w, existed) = show_aux(app, "login-devices", "/login-devices", (500., 520.))?;
            if existed {
                w.emit("login-devices-changed", ()).map_err(err)?;
            }
        }
        "get_login_devices_snapshot" => {
            if label != "login-devices" {
                return Err("Login devices snapshot requires the login-devices window".into());
            }
            return Ok(state
                .login_devices
                .lock()
                .map_err(err)?
                .clone()
                .unwrap_or(Value::Null));
        }
        "close_login_devices_window" => return close(app, "login-devices"),
        "close_about_window" => return close(app, "about"),
        "close_oss_notice_window" => return close(app, "oss-notice"),
        "close_login_window" => return close(app, "login"),
        "close_panel_window" => return close(app, "panel"),
        "close_update_window" => return close(app, "update"),
        "get_app_update_detail" => return Ok(state.update.lock().map_err(err)?.clone()),
        "set_latest_app_version" => {
            let latest = normalize_latest_version(args)?;
            *state.latest_app_version.lock().map_err(err)? = latest.clone();
            app.emit("cat-latest-app-version", latest).map_err(err)?;
            return Ok(json!(true));
        }
        "get_latest_app_version" => {
            return Ok(json!(state.latest_app_version.lock().map_err(err)?.clone()));
        }
        "get_maintenance_notice_payload" => {
            return Ok(state
                .maintenance
                .lock()
                .map_err(err)?
                .clone()
                .unwrap_or(Value::Null))
        }
        "has_maintenance_notice" => {
            return Ok(json!(state.maintenance.lock().map_err(err)?.is_some()))
        }
        "is_force_update_locked" => {
            let detail = state.update.lock().map_err(err)?;
            return Ok(json!(detail
                .get("forceUpdate")
                .or_else(|| detail.get("forced"))
                .and_then(Value::as_bool)
                .unwrap_or(false)));
        }
        "hide_main_after_maintenance_notice_ready" => main_window(app)?.hide().map_err(err)?,
        "resize_login_window_to_content" => {
            let p = payload(args);
            let width = number(p, "width")?;
            let height = number(p, "height")?;
            if width <= 0. || height <= 0. {
                return Err("Login dimensions must be positive".into());
            }
            let w = app
                .get_webview_window("login")
                .ok_or("Login window is unavailable")?;
            let keep_position = p
                .get("keepPosition")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            w.set_size(LogicalSize::new(width, height)).map_err(err)?;
            if !keep_position {
                center_on_main(app, &w)?;
            }
        }
        "should_close_panel_on_toggle" => {
            let visible = app.get_webview_window("panel").is_some_and(|w| {
                w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false)
            });
            return Ok(json!(visible));
        }
        "set_main_pet_sleeping" => {
            let sleeping = args
                .get("sleeping")
                .and_then(Value::as_bool)
                .ok_or("Missing sleeping state")?;
            state.pet_sleeping.store(sleeping, Ordering::Release);
        }
        "raise_panel_window_above_pets" => {
            let w = app
                .get_webview_window("panel")
                .ok_or("Panel window is unavailable")?;
            w.set_always_on_top(true).map_err(err)?;
            w.set_focus().map_err(err)?;
        }
        "set_panel_window_collapsed" => {
            let w = app
                .get_webview_window("panel")
                .ok_or("Panel window is unavailable")?;
            let collapsed = payload(args)
                .get("collapsed")
                .and_then(Value::as_bool)
                .ok_or("Missing collapsed state")?;
            let mut previous = state.panel_collapsed.lock().map_err(err)?;
            if *previous != collapsed {
                let size = w
                    .inner_size()
                    .map_err(err)?
                    .to_logical::<f64>(w.scale_factor().map_err(err)?);
                let min_width = if collapsed { 958. } else { 1100. };
                w.set_min_size(Some(LogicalSize::new(min_width, 760.)))
                    .map_err(err)?;
                let width = (size.width + if collapsed { -142. } else { 142. }).max(min_width);
                w.set_size(LogicalSize::new(width, size.height.max(760.)))
                    .map_err(err)?;
                *previous = collapsed;
            }
        }
        "set_main_hit_region" => {
            let update: HitUpdate = serde_json::from_value(payload(args).clone()).map_err(err)?;
            if update
                .regions
                .iter()
                .chain(update.input_regions.iter())
                .any(|r| !r.is_valid())
            {
                return Err("Invalid hit region geometry".into());
            }
            state.hit.write().map_err(err)?.apply(update);
            sync_cursor_ignore(app)?;
        }
        "set_main_force_cursor_ignore" => {
            // Windows fulfills this with native input child windows over the
            // WebView. macOS has none, so the main window keeps capturing its
            // hit regions; the request only resynchronizes click-through.
            args.get("enabled")
                .and_then(Value::as_bool)
                .ok_or("Missing enabled state")?;
            sync_cursor_ignore(app)?;
        }
        "set_main_swallow_mouse" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("Missing enabled state")?;
            state.hit.write().map_err(err)?.swallow = enabled;
            sync_cursor_ignore(app)?;
        }
        "set_main_window_fullscreen_shell" => {
            if let Some(bounds) = args.get("payload") {
                fit_shell_to_target(&main_window(app)?, bounds)?;
            } else {
                fullscreen_shell(app)?;
            }
        }
        "set_main_window_monitor_bounds" => {
            apply_cursor_ignore(app, true)?;
            state.hit.write().map_err(err)?.monitor_switch_ignore = true;
            if let Err(error) = fit_shell_to_target(&main_window(app)?, payload(args)) {
                state.hit.write().map_err(err)?.monitor_switch_ignore = false;
                sync_cursor_ignore(app)?;
                return Err(error);
            }
        }
        "finish_main_window_monitor_switch" => {
            state.hit.write().map_err(err)?.monitor_switch_ignore = false;
            sync_cursor_ignore(app)?;
        }
        "set_main_window_content_bounds" => {
            let p = payload(args);
            let width = number(p, "width")?;
            let height = number(p, "height")?;
            if width <= 0. || height <= 0. {
                return Err("Window dimensions must be positive".into());
            }
            let w = main_window(app)?;
            if p.get("x").is_some() || p.get("y").is_some() {
                w.set_position(LogicalPosition::new(number(p, "x")?, number(p, "y")?))
                    .map_err(err)?;
            }
            w.set_size(LogicalSize::new(width, height)).map_err(err)?;
        }
        "apply_main_window_position" => {
            let top = payload(args)
                .get("alwaysOnTop")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            main_window(app)?.set_always_on_top(top).map_err(err)?;
            // In the original fullscreen shell the Vue dock, not the OS window,
            // applies the selected corner; moving this window would move it twice.
            fullscreen_shell(app)?;
        }
        "sync_main_window_to_current_monitor" => {
            let w = main_window(app)?;
            w.set_visible_on_all_workspaces(true).map_err(err)?;
        }
        "sync_aux_windows_to_main_monitor" => {
            for (name, w) in app.webview_windows() {
                if name != "main" && name != "toast" {
                    center_on_main(app, &w)?;
                }
            }
        }
        "get_main_desktop_safe_area" => return safe_area(app),
        "get_main_display_monitor" => {
            // Resolve the main shell's real screen even when Settings initiated
            // the switch. Tao's point lookup takes logical screen coordinates.
            return serde_json::to_value(main_window(app)?.current_monitor().map_err(err)?)
                .map_err(err);
        }
        "get_main_taskbar_insets" => return Ok(safe_area(app)?["insets"].clone()),
        "set_overlay_cursor" | "set_native_input_cursor" => {
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("default");
            let cursor = match kind {
                "pointer" => tauri::CursorIcon::Hand,
                "grab" => tauri::CursorIcon::Grab,
                "grabbing" => tauri::CursorIcon::Grabbing,
                "default" => tauri::CursorIcon::Default,
                _ => return Err("Unsupported cursor".into()),
            };
            main_window(app)?.set_cursor_icon(cursor).map_err(err)?;
        }
        "ensure_main_taskbar_icon" => {
            apply_dock_visibility(app, false)?;
            main_window(app)?.set_skip_taskbar(false).map_err(err)?;
        }
        "set_main_skip_taskbar" => {
            let skip = args.get("skip").and_then(Value::as_bool).ok_or("Missing skip state")?;
            apply_dock_visibility(app, skip)?;
            main_window(app)?.set_skip_taskbar(skip).map_err(err)?;
        }
        "show_toast_overlay" => {
            let w = if let Some(w) = app.get_webview_window("toast") {
                w
            } else {
                build_window(app, "toast", "/toast", (620., 160.), false)?
            };
            center_on_main(app, &w)?;
            w.set_ignore_cursor_events(true).map_err(err)?;
            w.show().map_err(err)?;
        }
        "hide_toast_overlay" => {
            if label != "toast" {
                return Err("Only the toast overlay can hide itself".into());
            }
            if let Some(window) = app.get_webview_window("toast") {
                window.hide().map_err(err)?;
            }
        }
        "sync_native_menu" => return crate::menu::sync(app, args),
        "popup_main_dock_context_menu" => {
            return crate::menu::popup(
                app,
                &main_window(app)?,
                number(args, "x")?,
                number(args, "y")?,
            )
        }
        "restart_desktop_app" => {
            state.stop.store(true, Ordering::Release);
            app.request_restart();
        }
        "exit_app" => {
            state.stop.store(true, Ordering::Release);
            app.exit(0);
        }
        _ => return Err(format!("Unsupported native command {command} from {label}")),
    }
    Ok(Value::Null)
}

pub fn setup(app: &AppHandle) -> Result<(), String> {
    install_dock_activation_observer(app)?;
    let w = build_window(app, "main", "/", (900., 650.), false)?;
    fullscreen_shell(app)?;
    refresh_geometry(app, "main")?;
    apply_cursor_ignore(app, true)?;
    w.show().map_err(err)?;
    if cfg!(debug_assertions) && std::env::args().any(|arg| arg == "--inspect") {
        w.open_devtools();
    }
    let app_for_input = app.clone();
    app.state::<crate::input::InputMonitor>()
        .set_member_resolver(move |x, y| {
            let state = app_for_input.state::<WindowState>();
            let geometry = state.main_geometry.read().ok()?;
            if !geometry.scale.is_finite() || geometry.scale <= 0.0 {
                return None;
            }
            let (x, y) = (
                x / geometry.scale - geometry.left,
                y / geometry.scale - geometry.top,
            );
            let hit = state.hit.read().ok()?;
            hit.resolve_member(x, y)
        })?;
    let app_for_auxiliary = app.clone();
    app.state::<crate::input::InputMonitor>()
        .set_auxiliary_hit_test(move |x, y| {
            let state = app_for_auxiliary.state::<WindowState>();
            let Ok(geometry) = state.main_geometry.read() else {
                return false;
            };
            let (x, y) = (x / geometry.scale, y / geometry.scale);
            state
                .auxiliary
                .read()
                .is_ok_and(|regions| regions.values().any(|region| region.contains(x, y)))
        })?;
    let app_for_permission = app.clone();
    app.listen("mac-request-input-access", move |_| {
        let app = app_for_permission.clone();
        let handle = app.clone();
        if let Err(error) = app.run_on_main_thread(move || {
            if let Err(error) = crate::input::request_input_access(handle) {
                eprintln!("Input counting restart failed: {error}");
            }
        }) {
            eprintln!("Could not schedule input counting restart: {error}");
        }
    });
    // Cursor movement between regions needs polling. Every state change already
    // syncs itself on the main thread, so the poll only schedules a sync when the
    // applied window state lags the regions.
    std::thread::spawn({
        let app = app.clone();
        move || loop {
            if app.state::<WindowState>().stop.load(Ordering::Acquire) {
                break;
            }
            let Some(window) = app.get_webview_window("main") else {
                break;
            };
            let result = (|| -> Result<(), String> {
                let (x, y) = cursor_position_in_main_window(&window)?;
                let ignored = app
                    .state::<WindowState>()
                    .hit
                    .read()
                    .map_err(err)?
                    .should_ignore_cursor(x, y);
                let applied = app
                    .state::<WindowState>()
                    .cursor_ignored
                    .load(Ordering::Acquire);
                if applied != ignored {
                    let sync = app.clone();
                    app.run_on_main_thread(move || {
                        if let Err(error) = sync_cursor_ignore(&sync) {
                            eprintln!("Hit region update failed: {error}");
                        }
                    })
                    .map_err(err)?;
                }
                Ok(())
            })();
            if let Err(error) = result {
                eprintln!("Hit region update stopped: {error}");
                break;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PET: (f64, f64, f64, f64) = (0., 0., 200., 211.);
    const PET_PADDING: (f64, f64, f64, f64) = (-24., -120., 272., 331.);
    const ROOM_CAT: (f64, f64, f64, f64) = (208., 0., 200., 211.);
    const ROOM_CAT_PADDING: (f64, f64, f64, f64) = (184., -120., 272., 331.);

    fn region(rect: (f64, f64, f64, f64), member_id: Option<u64>) -> HitRegion {
        HitRegion {
            left: rect.0,
            top: rect.1,
            width: rect.2,
            height: rect.3,
            member_id,
        }
    }

    fn update(
        regions: Vec<HitRegion>,
        input_regions: Vec<HitRegion>,
        update_native_input: bool,
    ) -> HitUpdate {
        HitUpdate {
            regions,
            input_regions,
            update_native_input,
            window_passthrough: false,
            chest_only_input: false,
        }
    }

    fn rects(regions: &[HitRegion]) -> Vec<(f64, f64, f64, f64, Option<u64>)> {
        regions
            .iter()
            .map(|r| (r.left, r.top, r.width, r.height, r.member_id))
            .collect()
    }

    /// The own pet's controls inside their transparent dock padding, plus a room
    /// cat spawned 8 px away whose padded visual region encloses its input region.
    fn interactive_state() -> HitState {
        let mut state = HitState::default();
        state.apply(update(
            vec![region(PET_PADDING, None), region(ROOM_CAT_PADDING, None)],
            vec![region(PET, None), region(ROOM_CAT, Some(7))],
            true,
        ));
        state
    }

    #[test]
    fn room_members_resolve_inside_enclosing_visual_regions() {
        let state = interactive_state();
        assert_eq!(state.resolve_member(300., 100.), Some(7));
        assert_eq!(state.resolve_member(228., 100.), Some(7));
        assert_eq!(state.resolve_member(228., -50.), None);
        assert_eq!(state.resolve_member(100., 100.), None);
    }

    #[test]
    fn own_pet_input_regions_win_over_room_cats() {
        let mut state = HitState::default();
        state.apply(update(
            vec![],
            vec![region(PET, None), region((100., 0., 200., 211.), Some(7))],
            true,
        ));
        assert_eq!(state.resolve_member(150., 100.), None);
        assert_eq!(state.resolve_member(250., 100.), Some(7));
        state.apply(update(
            vec![],
            vec![region((100., 0., 200., 211.), Some(7)), region(PET, None)],
            true,
        ));
        assert_eq!(state.resolve_member(150., 100.), None);
        assert_eq!(state.resolve_member(250., 100.), Some(7));
    }

    #[test]
    fn topmost_room_cat_wins_overlaps() {
        let mut state = HitState::default();
        state.apply(update(
            vec![],
            vec![
                region((0., 0., 100., 100.), Some(5)),
                region((50., 0., 100., 100.), Some(7)),
            ],
            true,
        ));
        assert_eq!(state.resolve_member(75., 50.), Some(7));
        assert_eq!(state.resolve_member(25., 50.), Some(5));
        state.apply(update(
            vec![],
            vec![
                region((50., 0., 100., 100.), Some(7)),
                region((0., 0., 100., 100.), Some(5)),
            ],
            true,
        ));
        assert_eq!(state.resolve_member(75., 50.), Some(5));
    }

    #[test]
    fn visual_regions_never_resolve_members() {
        let mut state = interactive_state();
        state.regions = vec![region((0., 0., 1000., 1000.), Some(99))];
        assert_eq!(state.resolve_member(100., 100.), None);
        assert_eq!(state.resolve_member(300., 100.), Some(7));
        assert_eq!(state.resolve_member(700., 700.), None);
    }

    #[test]
    fn member_resolution_stops_for_game_modes_and_monitor_switches() {
        let mut state = interactive_state();
        state.monitor_switch_ignore = true;
        assert_eq!(state.resolve_member(300., 100.), None);
        state.monitor_switch_ignore = false;
        state.window_passthrough = true;
        assert_eq!(state.resolve_member(300., 100.), None);
        state.window_passthrough = false;
        state.chest_only_input = true;
        assert_eq!(state.resolve_member(300., 100.), None);
        state.chest_only_input = false;
        assert_eq!(state.resolve_member(300., 100.), Some(7));
    }

    #[test]
    fn drag_updates_preserve_input_regions() {
        let mut state = interactive_state();
        state.apply(update(
            vec![
                region((50., 40., 272., 331.), None),
                region(ROOM_CAT_PADDING, None),
            ],
            vec![],
            false,
        ));
        assert_eq!(
            rects(&state.input_regions),
            vec![(0., 0., 200., 211., None), (208., 0., 200., 211., Some(7))]
        );
        assert_eq!(
            rects(&state.regions),
            vec![
                (50., 40., 272., 331., None),
                (184., -120., 272., 331., None)
            ]
        );
        assert!(state.has_input_regions);
        assert_eq!(state.resolve_member(100., 100.), None);
        assert_eq!(state.resolve_member(300., 100.), Some(7));
        assert!(!state.should_ignore_cursor(100., 100.));
    }

    #[test]
    fn hit_update_reads_frontend_payload_and_defaults() {
        let update: HitUpdate = serde_json::from_value(json!({
            "regions": [{"left": 0, "top": 0, "width": 200, "height": 211, "memberId": 9}],
            "inputRegions": [{"left": 208, "top": 0, "width": 200, "height": 211, "memberId": 7}],
            "updateNativeInput": true,
            "windowPassthrough": false,
            "chestOnlyInput": true,
            "nativeInput": true
        }))
        .unwrap();
        assert!(update.update_native_input);
        assert!(update.chest_only_input);
        assert!(!update.window_passthrough);
        assert_eq!(update.input_regions[0].member_id, Some(7));
        assert_eq!(update.regions[0].member_id, Some(9));

        let update: HitUpdate = serde_json::from_value(json!({"regions": []})).unwrap();
        assert!(update.input_regions.is_empty());
        assert!(!update.update_native_input);
        assert!(!update.window_passthrough);
        assert!(!update.chest_only_input);
    }

    #[test]
    fn cursor_is_ignored_at_startup() {
        assert!(HitState::default().should_ignore_cursor(100., 100.));
    }

    #[test]
    fn cursor_captures_pet_and_room_cats_but_not_padding_or_desktop() {
        let state = interactive_state();
        assert!(!state.should_ignore_cursor(100., 100.));
        assert!(!state.should_ignore_cursor(300., 100.));
        assert!(!state.should_ignore_cursor(228., 100.));
        assert!(state.should_ignore_cursor(100., -50.));
        assert!(state.should_ignore_cursor(1000., 1000.));
    }

    #[test]
    fn visual_regions_apply_only_before_input_regions_arrive() {
        let mut state = HitState::default();
        state.apply(update(vec![region(PET_PADDING, None)], vec![], false));
        assert!(!state.should_ignore_cursor(100., -50.));
        assert!(state.should_ignore_cursor(1000., 1000.));
        state.apply(update(
            vec![region(PET_PADDING, None)],
            vec![region(PET, None)],
            true,
        ));
        assert!(state.should_ignore_cursor(100., -50.));
        assert!(!state.should_ignore_cursor(100., 100.));
    }

    #[test]
    fn swallow_captures_the_cursor_until_released() {
        let mut state = interactive_state();
        state.swallow = true;
        assert!(!state.should_ignore_cursor(1000., 1000.));
        state.swallow = false;
        assert!(state.should_ignore_cursor(1000., 1000.));
    }

    #[test]
    fn monitor_switch_ignores_cursor_until_finished() {
        let mut state = interactive_state();
        state.monitor_switch_ignore = true;
        state.swallow = true;
        assert!(state.should_ignore_cursor(100., 100.));
        state.swallow = false;
        state.apply(update(
            vec![region(PET_PADDING, None)],
            vec![region(PET, None)],
            true,
        ));
        assert!(state.should_ignore_cursor(100., 100.));
        state.monitor_switch_ignore = false;
        assert!(!state.should_ignore_cursor(100., 100.));
    }

    #[test]
    fn chest_only_game_mode_captures_only_reward_buttons() {
        let mut state = interactive_state();
        let mut chest_only = update(
            vec![region(PET_PADDING, None), region(ROOM_CAT_PADDING, None)],
            vec![region((10., 160., 40., 40.), None)],
            true,
        );
        chest_only.chest_only_input = true;
        state.apply(chest_only);
        assert!(!state.should_ignore_cursor(20., 170.));
        assert!(state.should_ignore_cursor(100., 100.));
        assert!(state.should_ignore_cursor(300., 100.));
    }

    #[test]
    fn full_passthrough_game_mode_ignores_the_cursor_everywhere() {
        let mut state = interactive_state();
        // A toggle during a failed-sync retry keeps the previous input regions.
        let mut passthrough = update(vec![], vec![], false);
        passthrough.window_passthrough = true;
        state.apply(passthrough);
        assert!(state.should_ignore_cursor(100., 100.));
        assert!(state.should_ignore_cursor(300., 100.));
    }

    #[test]
    fn hidden_pet_leaves_visual_toast_click_through() {
        let mut state = HitState::default();
        state.apply(update(
            vec![region((300., 100., 200., 60.), None)],
            vec![],
            false,
        ));
        assert!(!state.should_ignore_cursor(350., 120.));
        state.apply(update(
            vec![region((300., 100., 200., 60.), None)],
            vec![],
            true,
        ));
        assert!(state.should_ignore_cursor(350., 120.));
    }

    #[test]
    fn dock_policy_maps_skip_taskbar_and_detects_launchservices_drift() {
        use objc2_app_kit::NSApplicationActivationPolicy;

        assert!(!WindowState::default().skip_taskbar.load(Ordering::Acquire));
        assert!(matches!(
            activation_policy_for_skip_taskbar(false),
            tauri::ActivationPolicy::Regular
        ));
        assert!(matches!(
            activation_policy_for_skip_taskbar(true),
            tauri::ActivationPolicy::Accessory
        ));
        assert!(!dock_policy_needs_sync(
            NSApplicationActivationPolicy::Regular,
            false
        ));
        assert!(!dock_policy_needs_sync(
            NSApplicationActivationPolicy::Accessory,
            true
        ));
        // Showing or hiding the Dock icon requires an update.
        assert!(dock_policy_needs_sync(
            NSApplicationActivationPolicy::Regular,
            true
        ));
        assert!(dock_policy_needs_sync(
            NSApplicationActivationPolicy::Accessory,
            false
        ));
        // Unexpected policies (e.g. Prohibited) are reconciled back to the desired state.
        assert!(dock_policy_needs_sync(
            NSApplicationActivationPolicy::Prohibited,
            false
        ));
        assert!(dock_policy_needs_sync(
            NSApplicationActivationPolicy::Prohibited,
            true
        ));
    }

    #[test]
    fn latest_app_version_normalizes_strings_and_nulls() {
        assert_eq!(normalize_latest_version(&json!({})).unwrap(), None);
        assert_eq!(
            normalize_latest_version(&json!({ "version": null })).unwrap(),
            None
        );
        assert_eq!(
            normalize_latest_version(&json!({ "version": "   " })).unwrap(),
            None
        );
        assert_eq!(
            normalize_latest_version(&json!({ "version": " 1.0.7-mac.1 " })).unwrap(),
            Some("1.0.7-mac.1".into())
        );
        assert!(normalize_latest_version(&json!({ "version": 107 })).is_err());
    }
}

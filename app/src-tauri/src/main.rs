//! Tether desktop app: tray icon + settings window around the agent.
//!
//! Launched with `--viewer ADDR TOKEN` it instead becomes the remote-desktop
//! viewer window (the agent starts it that way; see `tether-viewer`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use std::path::PathBuf;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tether_agent::{Agent, AgentConfig, AgentEvent, PeerView, Settings};
use tether_net::Permissions;
use tether_proto::SystemAction;

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    format!("{e:#}")
}

#[derive(Serialize)]
struct AppState {
    device_id: String,
    addresses: Vec<String>,
    settings: Settings,
    peers: Vec<PeerView>,
    os: tether_proto::Os,
    displays: Vec<tether_proto::DisplayInfo>,
    /// Why notifications from this computer can't be read, if they can't.
    notify_problem: Option<String>,
}

#[tauri::command]
fn get_state(agent: State<'_, Agent>) -> CmdResult<AppState> {
    Ok(AppState {
        device_id: agent.device_id(),
        addresses: agent.local_addresses().iter().map(|a| a.to_string()).collect(),
        settings: agent.settings(),
        peers: agent.peers(),
        os: tether_proto::Os::current(),
        displays: agent.displays(),
        notify_problem: agent.notifications_status().filter(|(s, _)| s != "running").map(|(s, d)| d.unwrap_or(s)),
    })
}

#[tauri::command]
fn open_pairing(agent: State<'_, Agent>) -> String {
    agent.open_pairing()
}

#[tauri::command]
fn close_pairing(agent: State<'_, Agent>) {
    agent.close_pairing()
}

#[tauri::command]
async fn pair(agent: State<'_, Agent>, target: String, code: String) -> CmdResult<String> {
    agent.pair(&target, &code).await.map(|p| p.name).map_err(err)
}

/// Try to reach a paired device now.
#[tauri::command]
async fn reconnect(agent: State<'_, Agent>, peer_id: String) -> CmdResult<()> {
    agent.reconnect(&peer_id).await.map_err(err)
}

#[tauri::command]
async fn connect(agent: State<'_, Agent>, addr: String) -> CmdResult<()> {
    let addr = tether_agent::parse_peer_addr(&addr).map_err(err)?;
    agent.connect(addr).await.map_err(err)
}

#[tauri::command]
fn unpair(agent: State<'_, Agent>, peer_id: String) -> CmdResult<()> {
    agent.unpair(&peer_id).map_err(err)
}

#[tauri::command]
fn set_permissions(agent: State<'_, Agent>, peer_id: String, permissions: Permissions) -> CmdResult<()> {
    agent.set_permissions(&peer_id, permissions).map_err(err)
}

#[tauri::command]
fn send_files(agent: State<'_, Agent>, peer_id: String, paths: Vec<PathBuf>) -> CmdResult<Vec<u64>> {
    agent.send_files(&peer_id, paths).map_err(err)
}

#[tauri::command]
async fn system_action(agent: State<'_, Agent>, peer_id: String, action: SystemAction) -> CmdResult<()> {
    agent.system_action(&peer_id, action).await.map_err(err)
}

#[tauri::command]
async fn share(agent: State<'_, Agent>, peer_id: String, item: tether_proto::ShareItem) -> CmdResult<()> {
    agent.share(&peer_id, item).await.map_err(err)
}

#[tauri::command]
async fn wake(agent: State<'_, Agent>, peer_id: String) -> CmdResult<()> {
    agent.wake(&peer_id).await.map_err(err)
}

/// Measure the connection to a device (about 4 s).
#[tauri::command]
async fn speed_test(agent: State<'_, Agent>, peer_id: String) -> CmdResult<tether_net::LinkStats> {
    agent.speed_test(&peer_id).await.map_err(err)
}

#[tauri::command]
async fn start_remote(agent: State<'_, Agent>, peer_id: String, display: Option<u32>) -> CmdResult<()> {
    agent.start_remote(&peer_id, display).await.map_err(err)
}

#[tauri::command]
fn stop_remote(agent: State<'_, Agent>, peer_id: String) {
    agent.stop_remote(&peer_id)
}

#[tauri::command]
fn stop_hosting(agent: State<'_, Agent>, peer_id: String) {
    agent.stop_hosting(&peer_id)
}

#[tauri::command]
fn answer_remote(agent: State<'_, Agent>, request_id: u64, accept: bool) {
    agent.answer_remote_request(request_id, accept)
}

#[tauri::command]
fn save_settings(agent: State<'_, Agent>, settings: Settings) -> CmdResult<()> {
    agent.set_settings(settings).map_err(err)
}

/// Whether Tether can switch lid-close sleep off without asking (Mac).
#[tauri::command]
async fn lid_switch_installed() -> bool {
    tauri::async_runtime::spawn_blocking(tether_system::sleep_switch_installed).await.unwrap_or(false)
}

/// Ask for the admin password once and install the sleep switch rule.
#[tauri::command]
async fn install_lid_switch() -> CmdResult<()> {
    tauri::async_runtime::spawn_blocking(tether_system::install_sleep_switch).await.map_err(err)?.map_err(err)
}

/// Which OS permissions the features need, and whether they're granted.
#[derive(Serialize)]
struct PermissionStatus {
    screen_recording: bool,
    accessibility: bool,
}

#[tauri::command]
fn permission_status() -> PermissionStatus {
    PermissionStatus {
        screen_recording: tether_capture_permission(),
        accessibility: tether_input_permission(),
    }
}

fn tether_capture_permission() -> bool {
    // Only checks; the prompt appears the first time sharing starts.
    cfg!(not(target_os = "macos")) || mac_perms::screen()
}

fn tether_input_permission() -> bool {
    cfg!(not(target_os = "macos")) || mac_perms::accessibility()
}

#[cfg(target_os = "macos")]
mod mac_perms {
    use std::ffi::c_void;

    #[repr(C)]
    struct Opaque([u8; 0]);

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
        static kAXTrustedCheckOptionPrompt: *const c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: Opaque;
        static kCFTypeDictionaryValueCallBacks: Opaque;
        fn CFDictionaryCreate(
            alloc: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            count: isize,
            key_callbacks: *const Opaque,
            value_callbacks: *const Opaque,
        ) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    pub fn screen() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() }
    }
    pub fn accessibility() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    /// Ask macOS to show its prompt, which also lists this exact build in
    /// System Settings.
    pub fn request_screen() {
        unsafe {
            CGRequestScreenCaptureAccess();
        }
    }

    pub fn request_accessibility() {
        // SAFETY: plain CoreFoundation calls; the dictionary is released after use.
        unsafe {
            let keys = [kAXTrustedCheckOptionPrompt];
            let values = [kCFBooleanTrue];
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            AXIsProcessTrustedWithOptions(dict);
            if !dict.is_null() {
                CFRelease(dict);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod mac_perms {
    pub fn screen() -> bool {
        true
    }
    pub fn accessibility() -> bool {
        true
    }
}

/// macOS ties privacy permissions to the exact signed build, so after an
/// update (these builds aren't signed with a fixed certificate) the switch in
/// System Settings can be on for the old build only. Clear Tether's entry
/// and ask again, so the current build is the one listed.
#[tauri::command]
async fn fix_mac_permission(kind: String) -> CmdResult<()> {
    #[cfg(target_os = "macos")]
    {
        let service = match kind.as_str() {
            "screen" => "ScreenCapture",
            "accessibility" => "Accessibility",
            _ => return Err("unknown permission".into()),
        };
        let out = std::process::Command::new("tccutil").args(["reset", service, "app.tether.desktop"]).output().map_err(err)?;
        if !out.status.success() {
            tracing::warn!("tccutil reset {service}: {}", String::from_utf8_lossy(&out.stderr));
        }
        match kind.as_str() {
            "screen" => mac_perms::request_screen(),
            _ => mac_perms::request_accessibility(),
        }
        let anchor = if kind == "screen" { "Privacy_ScreenCapture" } else { "Privacy_Accessibility" };
        let _ = std::process::Command::new("open")
            .arg(format!("x-apple.systempreferences:com.apple.preference.security?{anchor}"))
            .spawn();
    }
    let _ = kind;
    Ok(())
}

/// Restart Tether (macOS applies Screen Recording only to a fresh start).
#[tauri::command]
async fn restart_app(app: AppHandle, agent: State<'_, Agent>) -> CmdResult<()> {
    agent.shutdown().await;
    app.restart();
}

#[derive(Clone, Serialize)]
struct UpdateProgress {
    downloaded: u64,
    total: Option<u64>,
}

/// Download the latest release, check its signature, install it and restart.
/// Progress is sent to the window as `update-progress` events.
#[tauri::command]
async fn install_update(app: AppHandle, agent: State<'_, Agent>) -> CmdResult<()> {
    use tauri_plugin_updater::UpdaterExt;
    let update = app
        .updater()
        .map_err(err)?
        .check()
        .await
        .map_err(err)?
        .ok_or("This version can't be installed from inside Tether. Download it from the release page instead.")?;
    tracing::info!("installing update {}", update.version);
    let mut downloaded = 0u64;
    let progress = app.clone();
    let bytes = update
        .download(
            |chunk, total| {
                downloaded += chunk as u64;
                let _ = progress.emit("update-progress", UpdateProgress { downloaded, total });
            },
            || {},
        )
        .await
        .map_err(err)?;
    // Close connections and release the ports before the files are replaced
    // (on Windows the installer also closes this process).
    agent.shutdown().await;
    update.install(bytes).map_err(err)?;
    app.restart();
}

/// Open the System Settings pane for a macOS privacy permission.
#[tauri::command]
fn open_privacy_settings(pane: String) -> CmdResult<()> {
    #[cfg(target_os = "macos")]
    {
        let anchor = match pane.as_str() {
            "screen" => "Privacy_ScreenCapture",
            "accessibility" => "Privacy_Accessibility",
            "files" => "Privacy_AllFiles",
            "localnetwork" => "Privacy_LocalNetwork",
            _ => return Err("unknown pane".into()),
        };
        std::process::Command::new("open")
            .arg(format!("x-apple.systempreferences:com.apple.preference.security?{anchor}"))
            .spawn()
            .map_err(err)?;
    }
    #[cfg(target_os = "windows")]
    {
        let uri = match pane.as_str() {
            "notifications" => "ms-settings:privacy-notifications",
            _ => return Err("unknown pane".into()),
        };
        std::process::Command::new("cmd").args(["/C", "start", "", uri]).spawn().map_err(err)?;
    }
    let _ = pane;
    Ok(())
}

/// Whether Windows Firewall lets other computers reach Tether: `None` when
/// not on Windows.
#[tauri::command]
async fn firewall_status() -> Option<bool> {
    #[cfg(target_os = "windows")]
    {
        return tauri::async_runtime::spawn_blocking(firewall::allowed).await.ok();
    }
    #[allow(unreachable_code)]
    None
}

/// Add the firewall rule (Windows asks for administrator approval).
#[tauri::command]
async fn allow_firewall() -> CmdResult<bool> {
    #[cfg(target_os = "windows")]
    {
        return tauri::async_runtime::spawn_blocking(firewall::allow).await.map_err(err)?.map_err(err);
    }
    #[allow(unreachable_code)]
    Ok(true)
}

#[cfg(target_os = "windows")]
mod firewall {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const RULE: &str = "Tether (LAN)";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub fn allowed() -> bool {
        Command::new("netsh")
            .args(["advfirewall", "firewall", "show", "rule", &format!("name={RULE}")])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Replace any rules Windows made for this program (a "Cancel" on its own
    /// prompt leaves block rules, which win over allow rules) with one allow
    /// rule, running netsh elevated. Returns whether the rule now exists.
    pub fn allow() -> anyhow::Result<bool> {
        let exe = std::env::current_exe()?.display().to_string().replace('\'', "''");
        let script = format!(
            "$exe = '{exe}'\n\
             $cmd = \"advfirewall firewall delete rule name=all dir=in program=`\"$exe`\" & \
             netsh advfirewall firewall add rule name=`\"{RULE}`\" dir=in action=allow program=`\"$exe`\" enable=yes profile=any\"\n\
             Start-Process cmd.exe -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList \"/c netsh $cmd\""
        );
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-EncodedCommand", &encode_ps(&script)])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !status.success() {
            anyhow::bail!("administrator approval was declined");
        }
        Ok(allowed())
    }

    /// PowerShell's -EncodedCommand takes base64 of UTF-16LE.
    fn encode_ps(s: &str) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut out = String::new();
        for c in bytes.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}

#[tauri::command]
fn log_path() -> Option<PathBuf> {
    LOG_PATH.get().cloned()
}

static LOG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Log to stderr and to `tether.log` in the config folder, so problems on
/// someone's machine can be diagnosed. The log is kept across starts (the
/// previous 2 MB move to `tether.old.log`). Panics are logged too.
fn init_logging(dir: &std::path::Path) {
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
    let path = dir.join("tether.log");
    if std::fs::metadata(&path).map(|m| m.len() > 2 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, dir.join("tether.old.log"));
    }
    let file = std::fs::create_dir_all(dir).and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(&path));
    match file {
        Ok(f) => {
            let _ = LOG_PATH.set(dir.join("tether.log"));
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::io::stderr.and(std::sync::Mutex::new(f)))
                .init();
        }
        Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
    tracing::info!("Tether {} on {}", env!("CARGO_PKG_VERSION"), std::env::consts::OS);
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Where files dragged to the screen edge can be dropped to go across: a
/// small bar under the pointer, shown only during such a drag. (x, y) is in
/// pointer coordinates: points on macOS, pixels on Windows.
fn place_drop_zone(w: &WebviewWindow, x: f64, y: f64, vertical: bool) {
    let (thick, long) = (12.0, 240.0);
    let (ww, wh) = if vertical { (thick, long) } else { (long, thick) };
    if cfg!(target_os = "macos") {
        let _ = w.set_size(tauri::LogicalSize::new(ww, wh));
        let _ = w.set_position(tauri::LogicalPosition::new(x - ww / 2.0, y - wh / 2.0));
    } else {
        let k = w.scale_factor().unwrap_or(1.0);
        let _ = w.set_size(tauri::PhysicalSize::new(ww * k, wh * k));
        let _ = w.set_position(tauri::PhysicalPosition::new((x - ww * k / 2.0).round() as i32, (y - wh * k / 2.0).round() as i32));
    }
    let _ = w.show();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--viewer") {
        if let Err(e) = tether_viewer::run(args.get(2).map(String::as_str).unwrap_or(""), args.get(3).map(String::as_str).unwrap_or("")) {
            eprintln!("viewer: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    let exe = std::env::current_exe().expect("current exe");
    let cfg = AgentConfig::desktop(Some((exe, vec!["--viewer".into()]))).expect("config folder");
    let log_dir = cfg.config_dir.clone();
    let start_hidden = args.iter().any(|a| a == "--minimized");

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .setup(move |app| {
            // Only now: a second launch exits in the single-instance plugin
            // before this, so it can't disturb the running copy's log.
            init_logging(&log_dir);
            let agent = tauri::async_runtime::block_on(Agent::start(cfg))?;
            app.manage(agent.clone());

            // Drop spot for dragging files to the other computer (hidden until needed).
            let drop_zone = WebviewWindowBuilder::new(app, "dropzone", WebviewUrl::App("dropzone.html".into()))
                .title("Drop to send across")
                .decorations(false)
                .always_on_top(true)
                .visible_on_all_workspaces(true)
                .skip_taskbar(true)
                .resizable(false)
                .shadow(false)
                .focused(false)
                .focusable(false)
                .visible(false)
                .inner_size(12.0, 240.0)
                .build()?;

            // Tray / menu-bar icon.
            let open = MenuItem::with_id(app, "open", "Open Tether", true, None::<&str>)?;
            let pair = MenuItem::with_id(app, "pair", "Pair a new device…", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Tether", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &pair, &quit])?;
            let tray = TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("app icon"))
                .tooltip("Tether")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "open" => show_main(app),
                    "pair" => {
                        show_main(app);
                        let _ = app.emit("ui", "open-pairing");
                    }
                    "quit" => {
                        let agent = app.state::<Agent>().inner().clone();
                        tauri::async_runtime::block_on(agent.shutdown());
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;

            // Forward agent events to the UI; surface requests that need an answer.
            let handle = app.handle().clone();
            let mut rx = agent.subscribe();
            tauri::async_runtime::spawn(async move {
                loop {
                    let ev = match rx.recv().await {
                        Ok(ev) => ev,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    };
                    match &ev {
                        AgentEvent::RemoteRequest { .. } | AgentEvent::PairingCode { .. } => show_main(&handle),
                        AgentEvent::DragEdge { show: true, x, y, vertical } => place_drop_zone(&drop_zone, *x, *y, *vertical),
                        AgentEvent::DragEdge { show: false, .. } => {
                            let _ = drop_zone.hide();
                        }
                        AgentEvent::Reveal { path } => {
                            if let Err(e) = tauri_plugin_opener::reveal_item_in_dir(path) {
                                tracing::warn!("showing {path}: {e}");
                            }
                        }
                        AgentEvent::Hosting { name, active, .. } => {
                            let tip = if *active { format!("Tether — {name} is viewing this screen") } else { "Tether".into() };
                            let _ = tray.set_tooltip(Some(tip));
                            if *active {
                                show_main(&handle);
                            }
                        }
                        _ => {}
                    }
                    let _ = handle.emit("agent", &ev);
                }
            });

            if start_hidden {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "dropzone" {
                // Files dragged onto the drop spot: take them across.
                if let WindowEvent::DragDrop(DragDropEvent::Enter { paths, .. }) = event {
                    if !paths.is_empty() {
                        window.app_handle().state::<Agent>().drop_across(paths.clone());
                    }
                    let _ = window.hide();
                }
                return;
            }
            // Closing the window keeps Tether running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            lid_switch_installed,
            install_lid_switch,
            open_pairing,
            close_pairing,
            pair,
            connect,
            reconnect,
            unpair,
            set_permissions,
            send_files,
            system_action,
            share,
            wake,
            start_remote,
            stop_remote,
            stop_hosting,
            answer_remote,
            save_settings,
            permission_status,
            open_privacy_settings,
            firewall_status,
            speed_test,
            fix_mac_permission,
            restart_app,
            install_update,
            allow_firewall,
            log_path,
        ])
        .build(tauri::generate_context!())
        .expect("error while running Tether")
        .run(|_app, _event| {
            // Opening Tether again while it runs (Dock icon, Finder,
            // Spotlight): bring back the window that closing only hid.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = _event {
                show_main(_app);
            }
        });
}

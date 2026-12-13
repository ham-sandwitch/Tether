//! Tether desktop app: tray icon + settings window around the agent.
//!
//! Launched with `--viewer ADDR TOKEN` it instead becomes the remote-desktop
//! viewer window (the agent starts it that way; see `tether-viewer`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::Serialize;
use std::path::PathBuf;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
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
}

#[tauri::command]
fn get_state(agent: State<'_, Agent>) -> CmdResult<AppState> {
    Ok(AppState {
        device_id: agent.device_id(),
        addresses: agent.local_addresses().iter().map(|a| a.to_string()).collect(),
        settings: agent.settings(),
        peers: agent.peers(),
        os: tether_proto::Os::current(),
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
async fn wake(agent: State<'_, Agent>, peer_id: String) -> CmdResult<()> {
    agent.wake(&peer_id).await.map_err(err)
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
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    pub fn screen() -> bool {
        unsafe { CGPreflightScreenCaptureAccess() }
    }
    pub fn accessibility() -> bool {
        unsafe { AXIsProcessTrusted() }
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

/// Log to stderr and to `tether.log` in the config folder (new each start),
/// so problems on someone's machine can be diagnosed. Panics are logged too.
fn init_logging(dir: &std::path::Path) {
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
    let file = std::fs::create_dir_all(dir).and_then(|_| std::fs::File::create(dir.join("tether.log")));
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
    init_logging(&cfg.config_dir);
    let start_hidden = args.iter().any(|a| a == "--minimized");

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .setup(move |app| {
            let agent = tauri::async_runtime::block_on(Agent::start(cfg))?;
            app.manage(agent.clone());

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
            // Closing the window keeps Tether running in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            open_pairing,
            close_pairing,
            pair,
            connect,
            unpair,
            set_permissions,
            send_files,
            system_action,
            wake,
            start_remote,
            stop_remote,
            stop_hosting,
            answer_remote,
            save_settings,
            permission_status,
            open_privacy_settings,
            firewall_status,
            allow_firewall,
            log_path,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Tether");
}

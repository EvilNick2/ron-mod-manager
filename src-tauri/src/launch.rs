//! Launch mode. Steam starts the manager as `<manager> --launch <game command>`. The game only exists once the
//! manager starts that command, so every path here ends in starting it.
//!
//! When the main window is open it gets the prompt and runs the update, the launch process waits for its "go".
//! Otherwise the launch process opens its own small window.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::Command;
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

use interprocess::local_socket::{prelude::*, GenericNamespaced, ListenerOptions, Name, Stream};
use serde::Serialize;
use tauri::{Emitter, Manager};
use tauri_plugin_opener::OpenerExt;

use crate::launch_opts::LAUNCH_FLAG;

/// Added by the manager's own Launch button after it already asked, so the launch process does not ask again
pub const CHECKED_FLAG: &str = "--rmm-checked";
const ANSWER_WAIT: Duration = Duration::from_secs(5);
const CHECK_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq)]
pub struct LaunchRequest {
    pub game: Vec<String>,
    pub checked: bool,
}

/// The game command after `--launch`, without our marker
pub fn parse_args(args: &[String]) -> Option<LaunchRequest> {
    let at = args.iter().position(|a| a == LAUNCH_FLAG)?;
    let rest = &args[at + 1..];
    let checked = rest.iter().any(|a| a == CHECKED_FLAG);
    let game = rest.iter().filter(|a| *a != CHECKED_FLAG).cloned().collect();
    Some(LaunchRequest { game, checked })
}

// Per user, and apart for dev builds, so two users or a dev build never answer each other
fn socket_name(role: &str) -> std::io::Result<Name<'static>> {
    let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default();
    let dev = if cfg!(debug_assertions) { "-dev" } else { "" };
    format!("rmm-{}{}-{}.sock", role, dev, user).to_ns_name::<GenericNamespaced>()
}

/// Starts the game with the environment Steam gave us and waits for it, returning its exit code
fn play(game: &[String]) -> i32 {
    let Some((program, args)) = game.split_first() else { return 1 };
    let mut cmd = Command::new(program);
    cmd.args(args);
    // Set by main.rs for our own window only
    cmd.env_remove("WEBKIT_DMABUF_RENDERER_FORCE_SHM");
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(0),
        Err(e) => {
            eprintln!("[LAUNCH] Could not start the game {:?}: {}", program, e);
            1
        }
    }
}

/// Asks an open main window to run the check. Some(()) once it says go, None when no main window answered.
fn ask_main_window() -> Option<()> {
    let stream = Stream::connect(socket_name("main").ok()?).ok()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        if reader.get_mut().write_all(b"launch\n").is_err() {
            return;
        }
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            let _ = tx.send(line.trim().to_string());
            line.clear();
        }
        // The main window closed or dropped us, which counts as go
        let _ = tx.send("go".to_string());
    });
    match rx.recv_timeout(ANSWER_WAIT) {
        Ok(first) if first == "go" => Some(()),
        Ok(_) => {
            let _ = rx.recv();
            Some(())
        }
        Err(_) => None,
    }
}

pub struct LaunchState {
    // Held so an opening main window can tell a launch process is updating and leaves its staging alone
    _guard: Option<interprocess::local_socket::Listener>,
}

/// Run from lib::run before anything else. Never returns.
pub fn run(req: LaunchRequest, mut context: tauri::Context<tauri::Wry>) -> ! {
    if req.checked || ask_main_window().is_some() {
        std::process::exit(play(&req.game));
    }
    // The main window's config opens it maximized, which a later resize cannot undo, so the small window is set up here
    for window in &mut context.config_mut().app.windows {
        window.maximized = false;
        window.width = 480.0;
        window.height = 600.0;
        window.min_width = None;
        window.min_height = None;
        window.resizable = false;
        window.center = true;
    }
    let guard = socket_name("launch").ok().and_then(|n| ListenerOptions::new().name(n).create_sync().ok());
    let built = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(LaunchState { _guard: guard })
        .setup(|app| {
            crate::accounts::init(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            is_launch_mode,
            launch_check,
            launch_update,
            launch_set_choice,
            launch_play,
            crate::forksync::sync_fork,
            crate::config::load_config,
        ])
        .build(context);
    match built {
        // Closing the window, or Play, both ask the app to exit, so the game starts either way. The event loop keeps
        // running while the game does, since a window left on a stopped loop shows as not responding.
        Ok(app) => {
            let game = req.game.clone();
            let started = std::sync::atomic::AtomicBool::new(false);
            app.run(move |_, event| {
                if let tauri::RunEvent::ExitRequested { api, .. } = event {
                    api.prevent_exit();
                    if !started.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let game = game.clone();
                        std::thread::spawn(move || std::process::exit(play(&game)));
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("[LAUNCH] The launch window failed, starting the game without a check: {}", e);
        }
    }
    std::process::exit(play(&req.game));
}

#[tauri::command]
pub fn is_launch_mode(app_handle: tauri::AppHandle) -> bool {
    app_handle.try_state::<LaunchState>().is_some()
}

#[derive(Serialize, Debug, Default)]
pub struct LaunchCheck {
    /// "none", "update", "fork" or "error"
    pub status: String,
    pub pack_id: Option<String>,
    pub pack_name: Option<String>,
    pub update: Option<crate::subscribe::UpdateCheck>,
    /// Set with status "fork", for an applied fork whose source changed
    pub fork: Option<crate::forksync::SyncPreview>,
    pub error: Option<String>,
    /// "ask", "always" or "never"
    pub choice: String,
}

fn choice(config: &crate::config::AppConfig) -> String {
    match config.launch_update_choice.as_deref() {
        Some("always") => "always".to_string(),
        Some("never") => "never".to_string(),
        _ => "ask".to_string(),
    }
}

/// Whether the applied pack has an update, giving up after a few seconds so a slow server never holds the game
#[tauri::command]
pub async fn launch_check(app_handle: tauri::AppHandle) -> LaunchCheck {
    let Ok(config) = crate::config::load_config(app_handle.clone()) else {
        return LaunchCheck { status: "none".into(), choice: "ask".into(), ..Default::default() };
    };
    let choice = choice(&config);
    let Some(pack_id) = crate::usage::active_pack_id(&config) else {
        return LaunchCheck { status: "none".into(), choice, ..Default::default() };
    };
    let pack_name = crate::vfs::get_mods_dir(&app_handle)
        .ok()
        .and_then(|dir| crate::packs::read_manifest(&dir.join(&pack_id)))
        .map(|m| m.name);
    let base = LaunchCheck { pack_id: Some(pack_id.clone()), pack_name, choice, ..Default::default() };
    if choice_is_never(&base.choice) {
        return LaunchCheck { status: "none".into(), ..base };
    }
    let is_fork = crate::vfs::get_mods_dir(&app_handle)
        .ok()
        .and_then(|dir| crate::packs::read_manifest(&dir.join(&pack_id)))
        .is_some_and(|m| m.upstream.is_some());
    let timed_out = || LaunchCheck {
        status: "error".into(),
        error: Some(format!("The pack server did not answer within {} seconds.", CHECK_WAIT.as_secs())),
        ..Default::default()
    };
    if is_fork {
        let fut = crate::forksync::fork_sync_preview(app_handle.clone(), pack_id.clone());
        return match within(CHECK_WAIT, fut).await {
            // Only the rows a sync applies by itself are offered here, the rest wait for a review in the manager
            Some(Ok(preview)) if preview.items.iter().any(|i| i.kind.is_automatic()) => {
                LaunchCheck { status: "fork".into(), fork: Some(preview), ..base }
            }
            Some(Ok(_)) => LaunchCheck { status: "none".into(), ..base },
            Some(Err(e)) => LaunchCheck { status: "error".into(), error: Some(e), ..base },
            None => LaunchCheck { pack_id: base.pack_id, pack_name: base.pack_name, choice: base.choice, ..timed_out() },
        };
    }
    match within(CHECK_WAIT, crate::subscribe::check_pack_updates(app_handle.clone())).await {
        Some(Ok(checks)) => match checks.into_iter().find(|c| c.pack_id == pack_id) {
            Some(c) if c.status == "available" => LaunchCheck { status: "update".into(), update: Some(c), ..base },
            Some(c) if c.status == "error" => LaunchCheck { status: "error".into(), error: c.error, ..base },
            _ => LaunchCheck { status: "none".into(), ..base },
        },
        Some(Err(e)) => LaunchCheck { status: "error".into(), error: Some(e), ..base },
        None => LaunchCheck { pack_id: base.pack_id, pack_name: base.pack_name, choice: base.choice, ..timed_out() },
    }
}

/// The future's result, or None when it takes longer than `wait`. It keeps running in the background then.
async fn within<T: Send + 'static>(wait: Duration, fut: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    tauri::async_runtime::spawn(async move {
        let _ = tx.send(fut.await);
    });
    tauri::async_runtime::spawn_blocking(move || rx.recv_timeout(wait).ok()).await.ok().flatten()
}

fn choice_is_never(choice: &str) -> bool {
    choice == "never"
}

#[tauri::command]
pub async fn launch_update(app_handle: tauri::AppHandle, pack_id: String) -> Result<crate::subscribe::UpdateSummary, String> {
    crate::subscribe::update_linked_pack(app_handle, pack_id).await
}

#[tauri::command]
pub fn launch_set_choice(app_handle: tauri::AppHandle, choice: String) -> Result<(), String> {
    let mut config = crate::config::load_config(app_handle.clone())?;
    config.launch_update_choice = match choice.as_str() {
        "always" | "never" => Some(choice),
        _ => None,
    };
    crate::config::save_config(app_handle, config)
}

/// Launch window only: hides the window and exits, and the exit starts the game (see run)
#[tauri::command]
pub fn launch_play(app_handle: tauri::AppHandle) {
    if app_handle.try_state::<LaunchState>().is_none() {
        return;
    }
    // Destroying the last window asks the app to exit, which run turns into starting the game
    match app_handle.get_webview_window("main") {
        Some(window) => {
            let _ = window.destroy();
        }
        None => app_handle.exit(0),
    }
}

/// Requests from launch processes waiting on the main window, by id
#[derive(Default)]
pub struct Pending(Mutex<HashMap<u64, mpsc::Sender<()>>>);

/// Set by the Launch button once its prompt is answered, so the wrapper Steam starts next does not ask again
static APPROVED_UNTIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const APPROVAL_WAIT: Duration = Duration::from_secs(60);

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Opens a small prompt window and returns a receiver that fires when it closes, answered or not.
/// A new window opens on top where the main one could not be raised, as on Wayland.
fn request_prompt(app: &tauri::AppHandle) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    app.state::<Pending>().0.lock().unwrap().insert(id, tx);
    let label = format!("launch-{}", id);
    let built = tauri::WebviewWindowBuilder::new(app, &label, tauri::WebviewUrl::App(format!("index.html?launch={}", id).into()))
        .title("RoN Mod Manager")
        .inner_size(480.0, 600.0)
        .resizable(false)
        .center()
        .focused(true)
        .build();
    match built {
        Ok(window) => {
            let app = app.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::Destroyed = event {
                    answer(&app, id);
                }
            });
        }
        Err(e) => {
            eprintln!("[LAUNCH] Could not open the prompt window, starting the game: {}", e);
            answer(app, id);
        }
    }
    rx
}

fn answer(app: &tauri::AppHandle, id: u64) {
    if let Some(tx) = app.state::<Pending>().0.lock().unwrap().remove(&id) {
        let _ = tx.send(());
    }
}

/// Main window: answers launch processes. Each one waits until the user is done with the prompt.
pub fn serve(app: tauri::AppHandle) {
    let Ok(name) = socket_name("main") else { return };
    let listener = match ListenerOptions::new().name(name).create_sync() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[LAUNCH] Not listening for game launches: {}", e);
            return;
        }
    };
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let app = app.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(conn);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim() != "launch" {
                    return;
                }
                let approved = APPROVED_UNTIL.lock().unwrap().take().is_some_and(|until| std::time::Instant::now() < until);
                if !approved {
                    if reader.get_mut().write_all(b"wait\n").is_err() {
                        return;
                    }
                    let _ = request_prompt(&app).recv();
                }
                let _ = reader.get_mut().write_all(b"go\n");
            });
        }
    });
}

/// A launch process holds its socket while its window is open
pub fn launch_window_open() -> bool {
    socket_name("launch").ok().and_then(|n| Stream::connect(n).ok()).is_some()
}

/// Prompt window of the main app: the user is done. Closing the window answers the launch.
#[tauri::command]
pub fn launch_reply(app_handle: tauri::AppHandle, id: u64, changed: bool) {
    if changed {
        let _ = app_handle.emit_to("main", "launch-changed", ());
    }
    match app_handle.get_webview_window(&format!("launch-{}", id)) {
        Some(window) => {
            let _ = window.destroy();
        }
        None => answer(&app_handle, id),
    }
}

/// The Launch button. Asks in the main window first, then starts the game through Steam with the marker
/// so a wrapper in the launch options does not ask again.
#[tauri::command]
pub fn launch_game(app_handle: tauri::AppHandle) -> Result<(), String> {
    let config = crate::config::load_config(app_handle.clone())?;
    let app_id = config.game_app_id.unwrap_or(1144200);
    let user_options = config.launch_options.unwrap_or_default();
    std::thread::spawn(move || {
        let _ = request_prompt(&app_handle).recv();
        // Steam asks the player to confirm any arguments in the URL, so the wrapper is let through by the socket instead
        *APPROVED_UNTIL.lock().unwrap() = Some(std::time::Instant::now() + APPROVAL_WAIT);
        let options = user_options.trim();
        let url = if options.is_empty() { format!("steam://run/{}", app_id) } else { format!("steam://run/{}//{}", app_id, options) };
        println!("[LAUNCH] Initiating game start for AppID: {} with URL: {}", app_id, url);
        match app_handle.opener().open_url(url, None::<&str>) {
            Ok(()) => crate::usage::report_launch(&app_handle),
            Err(e) => eprintln!("[LAUNCH] Failed to launch game: {}", e),
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_flag_is_not_launch_mode() {
        assert_eq!(parse_args(&args(&["ron-mod-manager"])), None);
    }

    #[test]
    fn takes_the_game_command_after_the_flag() {
        let req = parse_args(&args(&["mgr", "--launch", "/a/reaper", "SteamLaunch", "AppId=1144200", "--", "game.exe", "-dx12"])).unwrap();
        assert_eq!(req.game, args(&["/a/reaper", "SteamLaunch", "AppId=1144200", "--", "game.exe", "-dx12"]));
        assert!(!req.checked);
    }

    #[test]
    fn the_marker_is_removed_and_noted() {
        let req = parse_args(&args(&["mgr", "--launch", "C:\\Game\\ReadyOrNot.exe", "-dx12", "--rmm-checked"])).unwrap();
        assert_eq!(req.game, args(&["C:\\Game\\ReadyOrNot.exe", "-dx12"]));
        assert!(req.checked);
    }

    #[test]
    fn play_returns_the_exit_code_and_survives_a_missing_program() {
        #[cfg(unix)]
        assert_eq!(play(&args(&["sh", "-c", "exit 3"])), 3);
        assert_eq!(play(&args(&["/no/such/program-rmm"])), 1);
        assert_eq!(play(&[]), 1);
    }
}

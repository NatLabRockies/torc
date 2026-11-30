//! Torc Desktop: opens an SSH connection to an HPC login node, starts `torc-dash` there on a
//! private UNIX socket, forwards it to a local port, and shows the dashboard in a native window.
//!
//! Password/MFA prompts are routed to the GUI by pointing `SSH_ASKPASS` at this same executable;
//! when started with `TORC_DESKTOP_ASKPASS_ADDR` set it acts as the askpass helper and relays the
//! prompt to the running app over loopback.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::webview::{DownloadEvent, WebviewWindowBuilder};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, Url, Webview};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

const ASKPASS_ADDR: &str = "TORC_DESKTOP_ASKPASS_ADDR";
const ASKPASS_TOKEN: &str = "TORC_DESKTOP_ASKPASS_TOKEN";
/// Generous because the user may be typing a password and an MFA code.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(180);

struct AppState {
    /// The session's processes: ssh, or the local torc-dash, or both when the dashboard runs
    /// here and uses the login node's torc-dash for torc commands. Empty when disconnected.
    procs: Mutex<Vec<Child>>,
    /// The local connect page, to return to on disconnect.
    home_url: OnceLock<Url>,
    askpass_addr: String,
    askpass_token: String,
    next_prompt_id: AtomicU64,
    pending_prompts: Mutex<HashMap<u64, mpsc::Sender<Option<String>>>>,
    /// Temporary file of each download in progress, by URL.
    downloads: Mutex<HashMap<String, PathBuf>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectArgs {
    /// "ssh" (remote login node) or "local" (this computer).
    mode: String,
    host: String,
    setup: String,
    command: String,
    /// Have torc-dash start a private torc-server (--standalone).
    standalone: bool,
    /// Shared torc-server URL when not standalone. Empty: torc-dash uses TORC_API_URL or the
    /// torc config where it runs.
    server_url: String,
    /// Remote working directory (shell syntax such as `~/work` or `$SCRATCH` works). Empty: home.
    #[serde(default)]
    workdir: String,
    /// Login for a shared torc-server (TORC_USERNAME / TORC_PASSWORD). Blank: whatever the
    /// shell profile where torc-dash runs sets.
    /// With "ssh": run the dashboard on this computer, and use the login node's torc-dash only
    /// for torc commands, files, and AI chat (torc-dash --agent-url).
    #[serde(default)]
    split: bool,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

impl ConnectArgs {
    /// The entered server login as (variable, value) pairs; empty when none was entered or the
    /// server is private (it has no login).
    fn login(&self) -> Result<Vec<(&'static str, &str)>, String> {
        if self.standalone {
            return Ok(Vec::new());
        }
        let vars = [
            ("TORC_USERNAME", self.username.trim()),
            ("TORC_PASSWORD", self.password.as_str()),
        ];
        // Each value travels as one line of ssh's stdin.
        if vars.iter().any(|(_, v)| v.contains(['\n', '\r'])) {
            return Err("The server user name and password cannot contain line breaks".into());
        }
        Ok(vars.into_iter().filter(|(_, v)| !v.is_empty()).collect())
    }
}

#[derive(Serialize, Deserialize)]
struct AskpassRequest {
    token: String,
    prompt: String,
}

#[derive(Serialize, Deserialize)]
struct AskpassResponse {
    answer: Option<String>,
}

#[derive(Clone, Serialize)]
struct AskpassPrompt {
    id: u64,
    prompt: String,
}

fn main() {
    if let Ok(addr) = std::env::var(ASKPASS_ADDR) {
        std::process::exit(run_askpass_helper(&addr));
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind askpass listener");
    let state = AppState {
        procs: Mutex::new(Vec::new()),
        home_url: OnceLock::new(),
        askpass_addr: listener.local_addr().unwrap().to_string(),
        askpass_token: random_hex(),
        next_prompt_id: AtomicU64::new(0),
        pending_prompts: Mutex::new(HashMap::new()),
        downloads: Mutex::new(HashMap::new()),
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        // Also polyfills the Web Notification API, which the dashboard uses.
        .plugin(tauri_plugin_notification::init())
        .manage(state)
        .setup(move |app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let handle = handle.clone();
                    std::thread::spawn(move || {
                        let _ = handle_askpass(&handle, stream);
                    });
                }
            });

            // Created here rather than from the config alone, to handle downloads.
            let window = WebviewWindowBuilder::from_config(app, &app.config().app.windows[0])?
                .on_download(on_download)
                .build()?;
            let _ = app.state::<AppState>().home_url.set(window.url()?);
            let menu = Menu::default(app.handle())?;
            menu.append(&Submenu::with_items(
                app,
                "Connection",
                true,
                &[
                    &MenuItem::with_id(app, "reload", "Reload", true, Some("CmdOrCtrl+R"))?,
                    &PredefinedMenuItem::separator(app)?,
                    &MenuItem::with_id(
                        app,
                        "disconnect",
                        "Disconnect",
                        true,
                        Some("CmdOrCtrl+Shift+D"),
                    )?,
                ],
            )?)?;
            app.set_menu(menu)?;
            app.on_menu_event(|app, event| match event.id().as_ref() {
                "disconnect" => {
                    kill_ssh(&app.state::<AppState>());
                    go_home(app, false);
                }
                "reload" => {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.eval("location.reload()");
                    }
                }
                _ => {}
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![connect, askpass_reply])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                kill_ssh(&app.state::<AppState>());
            }
        });
}

#[tauri::command]
async fn connect(app: AppHandle, args: ConnectArgs) -> Result<(), String> {
    let handle = app.clone();
    let url = tauri::async_runtime::spawn_blocking(move || start_tunnel(&handle, &args))
        .await
        .map_err(|e| e.to_string())??;
    let window = app
        .get_webview_window("main")
        .ok_or("main window not found")?;
    window
        .navigate(url.parse().map_err(|e| format!("bad url {url}: {e}"))?)
        .map_err(|e| e.to_string())?;
    watch_connection(app);
    Ok(())
}

/// Returns to the connect page when ssh exits on its own (network drop, sleep, remote exit).
/// ServerAliveInterval makes ssh notice a dead link within ~90 s.
fn watch_connection(app: AppHandle) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let state = app.state::<AppState>();
            let mut procs = state.procs.lock().unwrap();
            if procs.is_empty() {
                return; // disconnected on purpose
            }
            if procs.iter_mut().any(|c| !matches!(c.try_wait(), Ok(None))) {
                drop(procs);
                kill_ssh(&state); // reap it and stop the rest of the session
                go_home(&app, true);
                return;
            }
        }
    });
}

/// Navigates back to the connect page; `#lost` tells it to show a reconnect prompt.
fn go_home(app: &AppHandle, lost: bool) {
    let (Some(window), Some(url)) = (
        app.get_webview_window("main"),
        app.state::<AppState>().home_url.get().cloned(),
    ) else {
        return;
    };
    let mut url = url;
    url.set_fragment(lost.then_some("lost"));
    let _ = window.navigate(url);
}

#[tauri::command]
fn askpass_reply(state: State<AppState>, id: u64, answer: Option<String>) {
    if let Some(tx) = state.pending_prompts.lock().unwrap().remove(&id) {
        let _ = tx.send(answer);
    }
}

/// Webviews ignore downloads unless handled. The webview needs a destination before a save dialog
/// could answer, so each download goes to a temporary file first; when it finishes, the user picks
/// where to keep it.
fn on_download(webview: Webview, event: DownloadEvent) -> bool {
    let app = webview.app_handle();
    let state = app.state::<AppState>();
    match event {
        DownloadEvent::Requested { url, destination } => {
            // The webview suggests <Downloads>/<name from Content-Disposition>.
            let name = destination
                .file_name()
                .map_or_else(|| "download".into(), |n| n.to_owned());
            let dir = std::env::temp_dir().join(format!("torc-desktop-{}", random_hex()));
            if let Err(e) = create_private_dir(&dir) {
                show_error(app, &format!("Download failed: {}: {e}", dir.display()));
                return false;
            }
            *destination = dir.join(name);
            state
                .downloads
                .lock()
                .unwrap()
                .insert(url.to_string(), destination.clone());
        }
        DownloadEvent::Finished { url, success, .. } => {
            let Some(tmp) = state.downloads.lock().unwrap().remove(url.as_str()) else {
                return true;
            };
            if success {
                save_download(app, tmp);
            } else {
                remove_temp(&tmp);
                show_error(app, &format!("Download failed: {url}"));
            }
        }
        _ => {}
    }
    true
}

/// Creates a directory only the current user can read, for staging downloads in the shared temp dir.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Asks where to save the finished download `tmp` and moves it there.
fn save_download(app: &AppHandle, tmp: PathBuf) {
    let name = tmp.file_name().unwrap_or_default().to_string_lossy();
    let mut dialog = app.dialog().file().set_file_name(name);
    if let Some(window) = app.get_webview_window("main") {
        dialog = dialog.set_parent(&window);
    }
    let app = app.clone();
    dialog.save_file(move |dest| {
        let result = match dest.map(|d| d.into_path()) {
            None => Ok(None), // cancelled
            Some(Ok(dest)) => move_file(&tmp, &dest).map(|()| Some(dest)),
            Some(Err(e)) => Err(e.to_string()),
        };
        remove_temp(&tmp);
        match result {
            Ok(Some(dest)) => {
                let _ = app
                    .notification()
                    .builder()
                    .title("Download saved")
                    .body(dest.display().to_string())
                    .show();
            }
            Ok(None) => {}
            Err(e) => show_error(&app, &format!("Could not save the download: {e}")),
        }
    });
}

/// Rename, or copy when `dest` is on another file system.
fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::rename(from, to)
        .or_else(|_| std::fs::copy(from, to).map(|_| ()))
        .map_err(|e| format!("{}: {e}", to.display()))
}

/// Removes a download's temporary file and the directory made for it.
fn remove_temp(tmp: &Path) {
    if let Some(dir) = tmp.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn show_error(app: &AppHandle, message: &str) {
    app.dialog()
        .message(message)
        .kind(MessageDialogKind::Error)
        .show(|_| {});
}

/// Starts torc-dash (over SSH, locally, or both) and waits until it answers on a local port.
/// Returns the dashboard URL.
fn start_tunnel(app: &AppHandle, args: &ConnectArgs) -> Result<String, String> {
    let state = app.state::<AppState>();
    kill_ssh(&state);
    // A failure part-way (say, the local torc-dash after ssh is up) must not leave the rest of
    // the session running: nothing watches it until connecting succeeds.
    start_session(app, &state, args).inspect_err(|_| kill_ssh(&state))
}

fn start_session(app: &AppHandle, state: &AppState, args: &ConnectArgs) -> Result<String, String> {
    let local = args.mode == "local";
    let split = !local && args.split;
    if split {
        check_split(args)?;
    }
    let login = args.login()?;
    let port = local_port(if local { "local" } else { args.host.trim() })?;
    let mut agent_url = None;
    if !local {
        // The dashboard keeps the target's stable port; when it runs here, the forward to the
        // login node's torc-dash takes any free one. ssh fails (ExitOnForwardFailure) rather
        // than moving if its port gets taken.
        let forward = if split { free_port()? } else { port };
        // The remote script reads these two lines before starting torc-dash. Sent on stdin, not
        // in the command, so other users on the login node cannot read them from ps.
        let value = |var| login.iter().find(|(k, _)| *k == var).map_or("", |(_, v)| v);
        let lines = (!login.is_empty())
            .then(|| format!("{}\n{}\n", value("TORC_USERNAME"), value("TORC_PASSWORD")));
        let cmd = ssh_command(state, args, forward)?;
        run_until_ready(state, cmd, "ssh", lines.as_deref(), Some(forward))?;
        if let Err(e) = push_chat_settings(forward) {
            // Not fatal: the AI Chat tab then shows its setup form.
            eprintln!("Could not send AI Chat settings to torc-dash: {e}");
        }
        if !split {
            // Over SSH torc-dash uses a private UNIX socket and needs no token.
            return Ok(format!("http://127.0.0.1:{port}/"));
        }
        agent_url = Some(format!("http://127.0.0.1:{forward}"));
    }

    // A local torc-dash listens on TCP, where it requires a token. Passed by environment so
    // other users cannot read it from ps.
    let token = random_hex();
    let mut cmd = local_command(app, args, port, agent_url.as_deref())?;
    cmd.env("TORC_DASH_TOKEN", &token);
    // On Unix under other names, which the command line renames after the login shell has read
    // its profile (see LOGIN_SH): set directly, a profile that exports TORC_PASSWORD would
    // replace the entered one. Windows runs no profile.
    for (var, value) in &login {
        let prefix = if cfg!(unix) { "DESKTOP_" } else { "" };
        cmd.env(format!("{prefix}{var}"), value);
    }
    // Have the bundled torc-dash run the bundled tools, not whatever PATH finds.
    for (var, name) in [
        ("TORC_BIN", "torc"),
        ("TORC_SERVER_BIN", "torc-server"),
        ("TORC_MCP_SERVER_BIN", "torc-mcp-server"),
    ] {
        if let Some(path) = bundled(name) {
            cmd.env(var, path);
        }
    }
    // torc-dash reports the port it bound (the same one, barring a race).
    let port = run_until_ready(state, cmd, "torc-dash", None, None)?;
    Ok(format!("http://127.0.0.1:{port}/?token={token}"))
}

/// Running the dashboard here with the login node's torc-dash for torc commands needs one
/// torc-server that both can reach under the same URL.
fn check_split(args: &ConnectArgs) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    const ELSE: &str = "Choose \"Run the dashboard on the login node\" instead.";
    if args.standalone {
        return Err(format!(
            "A private torc-server runs on the login node, out of this computer's reach. {ELSE}"
        ));
    }
    let url = args.server_url.trim();
    if url.is_empty() {
        return Err("Enter the torc-server URL to run the dashboard on this computer.".into());
    }
    let parsed = Url::parse(url).map_err(|e| format!("Bad torc-server URL {url}: {e}"))?;
    let host = parsed.host_str().unwrap_or_default();
    let loopback = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if loopback {
        return Err(format!(
            "{url} names a different machine here than on the login node. Use the server's \
             host name. {ELSE}"
        ));
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let reached = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())
        .and_then(|mut addrs| {
            addrs
                .find_map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).ok())
                .ok_or_else(|| "no answer".to_string())
        });
    reached
        .map(drop)
        .map_err(|e| format!("This computer cannot reach {url} ({e}). {ELSE}"))
}

/// Starts `cmd` as part of the session and waits until a dashboard answers on `port`, or on
/// the port torc-dash reports when `port` is None. `stdin_lines` are written to its stdin, which
/// stays open. On failure the whole session is stopped. Returns the port.
fn run_until_ready(
    state: &AppState,
    mut cmd: Command,
    what: &str,
    stdin_lines: Option<&str>,
    port: Option<u16>,
) -> Result<u16, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        // Own process group, so disconnecting also stops anything torc-dash started
        // (e.g. its managed torc-server) and the askpass helper.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run {what}: {e}"))?;
    let pid = child.id();

    // Drain output (ssh errors + torc-dash logs) so the pipes never fill; keep the tail and
    // pick up the port torc-dash reports.
    let tail = Arc::new(Mutex::new(String::new()));
    let reported = Arc::new(AtomicU16::new(0));
    drain(child.stdout.take().unwrap(), &tail, &reported);
    drain(child.stderr.take().unwrap(), &tail, &reported);
    let tail_text = || tail.lock().unwrap().clone();

    let sent = match (stdin_lines, child.stdin.as_mut()) {
        (Some(lines), Some(stdin)) => stdin.write_all(lines.as_bytes()),
        _ => Ok(()),
    };
    // Register the child now so Disconnect or quitting the app can stop it mid-connect.
    state.procs.lock().unwrap().push(child);
    if let Err(e) = sent {
        kill_ssh(state);
        return Err(format!("Failed to send the server login to {what}: {e}"));
    }
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        let status = match state
            .procs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|c| c.id() == pid)
        {
            Some(c) => c.try_wait(),
            None => return Err("Connection cancelled".into()),
        };
        if let Ok(Some(status)) = status {
            std::thread::sleep(Duration::from_millis(200)); // let the readers catch up
            kill_ssh(state); // reap it and stop anything it left behind
            return Err(format!("{what} exited ({status})\n{}", tail_text()));
        }
        let port = port.unwrap_or_else(|| reported.load(Ordering::Relaxed));
        if port != 0 && dashboard_ready(port) {
            return Ok(port);
        }
        if Instant::now() > deadline {
            kill_ssh(state);
            return Err(format!("Timed out waiting for torc-dash\n{}", tail_text()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

/// Local port for the dashboard. The same target (a host, or "local") gets the same port each
/// time it is free, so the dashboard keeps one origin and its saved settings (theme, editor draft,
/// chat setup) across reconnects. Falls back to any free port.
fn local_port(target: &str) -> Result<u16, String> {
    let preferred = stable_port(target);
    TcpListener::bind(("127.0.0.1", preferred))
        .or_else(|_| TcpListener::bind("127.0.0.1:0"))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

/// A port in 20000..30000 from an FNV-1a hash of `target`: stable across runs and builds, and
/// outside the OS ephemeral ranges.
fn stable_port(target: &str) -> u16 {
    let hash = target.bytes().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    });
    20000 + (hash % 10000) as u16
}

/// Reads `stream` line by line on a thread, keeping the last few KB in `tail` and storing the
/// port from torc-dash's "Dashboard available at http://host:port" log line in `port`.
fn drain(stream: impl Read + Send + 'static, tail: &Arc<Mutex<String>>, port: &Arc<AtomicU16>) {
    let (tail, port) = (tail.clone(), port.clone());
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some(p) = reported_port(&line) {
                port.store(p, Ordering::Relaxed);
            }
            // ssh logs this for each readiness probe sent before the remote socket exists.
            if line.starts_with("channel ") && line.contains(": open failed: ") {
                continue;
            }
            let mut t = tail.lock().unwrap();
            t.push_str(&line);
            t.push('\n');
            if t.len() > 8192 {
                let cut = t.len() - 4096;
                let cut = (cut..t.len()).find(|&i| t.is_char_boundary(i)).unwrap();
                t.drain(..cut);
            }
        }
    });
}

fn reported_port(line: &str) -> Option<u16> {
    let rest = line.split("Dashboard available at http://").nth(1)?;
    let digits: String = rest
        .rsplit_once(':')?
        .1
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok().filter(|&p| p != 0)
}

/// A program shipped next to this app's executable (Tauri `externalBin` in release bundles).
fn bundled(name: &str) -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let path = exe.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    path.is_file().then_some(path)
}

/// torc-dash on this computer, listening on 127.0.0.1:<port>. Runs through the user's login
/// shell so PATH from their profile applies (apps launched from Finder get a minimal PATH).
/// With `agent_url`, it leaves the torc commands to the torc-dash there.
fn local_command(
    app: &AppHandle,
    args: &ConnectArgs,
    port: u16,
    agent_url: Option<&str>,
) -> Result<Command, String> {
    // The working directory entered with an agent is the login node's.
    let workdir = if agent_url.is_some() {
        ""
    } else {
        args.workdir.as_str()
    };
    let agent = agent_url.map_or(String::new(), |u| format!(" --agent-url {}", quote_arg(u)));
    let flags = server_flags(args, quote_arg, || {
        // The private server's database lives in the app's data folder.
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(quote_arg(&dir.join("torc.db").to_string_lossy()))
    })?;
    // Release bundles ship torc-dash next to the app; fall back to PATH for dev builds.
    let program = bundled("torc-dash").map_or_else(
        || args.command.trim().to_string(),
        |p| quote_arg(&p.to_string_lossy()),
    );
    let line = format!("{program} --host 127.0.0.1 --port {port}{flags}{agent}");
    #[cfg(unix)]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let mut cmd = Command::new(shell);
        // Common install locations that a GUI app's PATH lacks, in case the profile doesn't add
        // them. The script runs under /bin/sh because the login shell may be csh or fish.
        let script = format!(
            "PATH=\"$PATH:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin\"; {LOGIN_SH}exec {line}"
        );
        cmd.arg("-lc")
            .arg(format!("exec /bin/sh -c {}", sh_quote(&script)));
        cmd.stdin(Stdio::null());
        set_work_dir(&mut cmd, workdir)?;
        Ok(cmd)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("cmd");
        // raw_arg: Rust's own quoting (\") is not what cmd.exe expects. /S strips the outer quotes.
        cmd.raw_arg(format!("/S /C \"{line}\""))
            .stdin(Stdio::null());
        set_work_dir(&mut cmd, workdir)?;
        Ok(cmd)
    }
}

/// Applies the server login passed as DESKTOP_TORC_USERNAME / DESKTOP_TORC_PASSWORD (see
/// `start_session`), leaving the profile's values alone when one is not given.
#[cfg(unix)]
const LOGIN_SH: &str = "[ -z \"$DESKTOP_TORC_USERNAME\" ] || export TORC_USERNAME=\"$DESKTOP_TORC_USERNAME\"; \
     [ -z \"$DESKTOP_TORC_PASSWORD\" ] || export TORC_PASSWORD=\"$DESKTOP_TORC_PASSWORD\"; \
     unset DESKTOP_TORC_USERNAME DESKTOP_TORC_PASSWORD; ";

/// torc-dash flags selecting its torc-server: a private localhost-only one, a shared URL, or
/// (empty) whatever TORC_API_URL / the torc config says. `database` gives the quoted db path.
fn server_flags(
    args: &ConnectArgs,
    quote: fn(&str) -> String,
    database: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let url = args.server_url.trim();
    Ok(if args.standalone {
        format!(
            " --standalone --server-host 127.0.0.1 --database {}",
            database()?
        )
    } else if url.is_empty() {
        String::new()
    } else if url.starts_with("http://") || url.starts_with("https://") {
        format!(" --api-url {}", quote(url))
    } else {
        return Err(format!(
            "torc-server URL must start with http:// or https://: {url}"
        ));
    })
}

/// Where local torc-dash runs: `workdir`, or the home directory when blank (apps launched from
/// Finder start in `/`, and torc writes relative paths such as `torc_output/`). `~/` and
/// relative paths resolve against home.
fn set_work_dir(cmd: &mut Command, workdir: &str) -> Result<(), String> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if let Some(dir) = resolve_work_dir(home.map(std::path::PathBuf::from), workdir) {
        if !dir.is_dir() {
            return Err(format!("Working directory not found: {}", dir.display()));
        }
        cmd.current_dir(dir);
    }
    Ok(())
}

fn resolve_work_dir(home: Option<std::path::PathBuf>, workdir: &str) -> Option<std::path::PathBuf> {
    let w = workdir.trim();
    let rel = w
        .strip_prefix("~/")
        .or_else(|| w.strip_prefix("~\\"))
        .unwrap_or(if w == "~" { "" } else { w });
    match home {
        // join() keeps an absolute `rel` as is.
        Some(home) if !rel.is_empty() => Some(home.join(rel)),
        Some(home) => Some(home),
        None => (!rel.is_empty()).then(|| rel.into()),
    }
}

/// `ssh -L 127.0.0.1:<port>:<remote socket> host <script>`: starts torc-dash on the login node
/// on a private UNIX socket and forwards it here.
fn ssh_command(state: &AppState, args: &ConnectArgs, port: u16) -> Result<Command, String> {
    let host = args.host.trim();
    if host.is_empty() || host.starts_with('-') {
        return Err("Enter a host such as user@login.example.org".into());
    }
    let socket = format!("/tmp/torc-desktop-{}.sock", random_hex());
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=30",
        // Hide login banners and notices so real errors are visible in the app.
        "-o",
        "LogLevel=ERROR",
    ])
    .arg("-L")
    .arg(format!("127.0.0.1:{port}:{socket}"))
    .arg("--")
    .arg(host)
    .arg(remote_command(
        &args.setup,
        &args.workdir,
        &format!(
            "{}{}",
            args.command.trim(),
            // $HOME expands in the remote bash.
            server_flags(args, sh_quote, || Ok("\"$HOME/torc-desktop.db\"".into()))?
        ),
        &socket,
        !args.login()?.is_empty(),
    ))
    .env("SSH_ASKPASS", exe)
    .env("SSH_ASKPASS_REQUIRE", "force")
    .env(ASKPASS_ADDR, &state.askpass_addr)
    .env(ASKPASS_TOKEN, &state.askpass_token)
    .stdin(Stdio::piped()); // held open; the remote side stops torc-dash when it closes
    Ok(cmd)
}

/// One-line script for the remote login shell. Kept free of newlines and `!` so it also survives
/// csh/tcsh login shells. torc-dash runs under `bash -l` so `module`/PATH setup is available; a
/// watcher stops it when our ssh stdin closes (app quit or dropped connection). With `login`,
/// the first two stdin lines are the torc-server user name and password (either may be empty,
/// which leaves the profile's value alone).
fn remote_command(setup: &str, workdir: &str, command: &str, socket: &str, login: bool) -> String {
    let setup = setup.trim().trim_end_matches(';').trim();
    let setup = if setup.is_empty() {
        String::new()
    } else {
        format!("{setup}; ")
    };
    // Left unquoted, like `setup`, so `~` and `$VARS` expand.
    let workdir = workdir.trim();
    let cd = if workdir.is_empty() {
        String::new()
    } else {
        format!("cd {workdir} || exit 1; ")
    };
    // After the profile and before `setup`, so the entered login wins over the profile's.
    let login = if login {
        "IFS= read -r U; IFS= read -r P; [ -z \"$U\" ] || export TORC_USERNAME=\"$U\"; \
         [ -z \"$P\" ] || export TORC_PASSWORD=\"$P\"; "
    } else {
        ""
    };
    let script = format!(
        "S={socket}; trap 'rm -f \"$S\"' EXIT; exec 3<&0; {login}{cd}{setup}{command} --socket \"$S\" & \
         pid=$(jobs -p %%); {{ cat <&3; kill $pid; }} >/dev/null 2>&1 & wait $pid",
        command = command.trim(),
    );
    format!("bash -lc {}", sh_quote(&script))
}

/// Quotes one argument for the local shell: POSIX `sh` on Unix, `cmd.exe` on Windows
/// (Windows paths cannot contain `"`).
fn quote_arg(s: &str) -> String {
    if cfg!(windows) {
        format!("\"{s}\"")
    } else {
        sh_quote(s)
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The SSH forward accepts connections before the remote socket exists, so check for a real
/// HTTP 200 rather than just a TCP connect.
fn dashboard_ready(port: u16) -> bool {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let mut status = [0u8; 12]; // "HTTP/1.1 200"
    s.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .is_ok()
        && s.read_exact(&mut status).is_ok()
        && status.ends_with(b" 200")
}

/// Sends the AI Chat settings in this computer's torc user config file to the remote torc-dash at
/// `port`, overriding any it read on the login node, so they need not be set there. The key goes
/// through the SSH tunnel into torc-dash's memory only: never to disk or a command line there.
fn push_chat_settings(port: u16) -> Result<(), String> {
    let Some(path) = dirs::config_dir().map(|d| d.join("torc").join("config.toml")) else {
        return Ok(());
    };
    let Some(body) = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| chat_settings(&t))
    else {
        return Ok(());
    };
    let body = body.to_string();
    let mut s = TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    write!(
        s,
        "POST /api/chat/configure HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .map_err(|e| e.to_string())?;
    let mut response = String::new();
    let _ = s.read_to_string(&mut response);
    if response.split_whitespace().nth(1) == Some("200") {
        Ok(())
    } else {
        let status = response.lines().next().unwrap_or("no response");
        let detail = response.split("\r\n\r\n").nth(1).unwrap_or("");
        Err(format!("{status} {detail}"))
    }
}

/// The body of torc-dash's POST /api/chat/configure from a torc config file's `[dash.chat]`, or
/// None if it has no such section or no key (Ollama needs none).
fn chat_settings(config: &str) -> Option<serde_json::Value> {
    let table: toml::Table = config.parse().ok()?;
    let chat = table.get("dash")?.get("chat")?.as_table()?;
    let get = |k: &str| {
        chat.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let mut provider = get("provider").unwrap_or("anthropic").to_lowercase();
    let api_key = match get("api_key") {
        Some(key) => key,
        None if provider == "ollama" => "ollama",
        None => return None,
    };
    // The endpoint's "anthropic" setup ignores base_url and auth_header; "custom" uses them.
    if provider == "anthropic" && get("base_url").is_some() {
        provider = "custom".into();
    }
    let mut body = serde_json::json!({ "provider": provider, "api_key": api_key });
    for k in ["model", "base_url", "auth_header", "foundry_resource"] {
        if let Some(v) = get(k) {
            body[k] = v.into();
        }
    }
    Some(body)
}

fn kill_ssh(state: &AppState) {
    // Dropping the senders answers any open password prompt with "cancel", which unblocks its
    // handler thread and makes the askpass helper exit.
    state.pending_prompts.lock().unwrap().clear();
    let procs = std::mem::take(&mut *state.procs.lock().unwrap());
    for mut child in procs {
        // Stop the whole process group/tree (torc-dash plus any server it started), then make
        // sure the direct child is gone.
        #[cfg(unix)]
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{}", child.id())])
            .stderr(Stdio::null()) // the group may already be gone
            .status();
        #[cfg(windows)]
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// App side of askpass: forward the prompt to the UI and wait for the user's answer.
fn handle_askpass(app: &AppHandle, mut stream: TcpStream) -> io::Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let req: AskpassRequest = serde_json::from_str(&line)?;
    let state = app.state::<AppState>();
    if req.token != state.askpass_token {
        return Ok(());
    }
    let id = state.next_prompt_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    state.pending_prompts.lock().unwrap().insert(id, tx);
    app.emit(
        "askpass",
        AskpassPrompt {
            id,
            prompt: req.prompt,
        },
    )
    .map_err(io::Error::other)?;
    let answer = rx.recv().ok().flatten();
    serde_json::to_writer(&mut stream, &AskpassResponse { answer })?;
    Ok(())
}

/// Helper side of askpass, invoked by ssh as `<exe> "<prompt>"`. Prints the answer on success;
/// a non-zero exit tells ssh the user cancelled.
fn run_askpass_helper(addr: &str) -> i32 {
    let request = AskpassRequest {
        token: std::env::var(ASKPASS_TOKEN).unwrap_or_default(),
        prompt: std::env::args().nth(1).unwrap_or_default(),
    };
    let result = (|| -> io::Result<AskpassResponse> {
        let mut s = TcpStream::connect(addr)?;
        writeln!(s, "{}", serde_json::to_string(&request)?)?;
        s.shutdown(Shutdown::Write)?;
        Ok(serde_json::from_reader(s)?)
    })();
    match result {
        Ok(AskpassResponse {
            answer: Some(answer),
        }) => {
            println!("{answer}");
            0
        }
        _ => 1,
    }
}

/// 128 bits from std's randomly keyed SipHash; enough for a socket name and a loopback token.
fn random_hex() -> String {
    let a = RandomState::new().hash_one(0u8);
    let b = RandomState::new().hash_one(1u8);
    format!("{a:016x}{b:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_settings_from_config() {
        let body = chat_settings(
            "[dash]\nport = 1\n[dash.chat]\nprovider = \"custom\"\nbase_url = \"https://gw\"\n\
             auth_header = \"Authorization\"\nmodel = \"m\"\napi_key = \"k\"\n",
        )
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({"provider": "custom", "api_key": "k", "model": "m",
                "base_url": "https://gw", "auth_header": "Authorization"})
        );
        // Anthropic with a base URL goes through the endpoint's "custom" setup.
        let body =
            chat_settings("[dash.chat]\nbase_url = \"https://gw\"\napi_key = \"k\"").unwrap();
        assert_eq!(body["provider"], "custom");
        // Nothing to send without a section or a key; Ollama needs no key.
        assert_eq!(chat_settings("[dash]\nport = 1\n"), None);
        assert_eq!(chat_settings("[dash.chat]\nprovider = \"openai\"\n"), None);
        assert_eq!(
            chat_settings("[dash.chat]\nprovider = \"ollama\"\n").unwrap()["api_key"],
            "ollama"
        );
    }

    #[test]
    fn remote_command_quotes_for_login_shell() {
        let cmd = remote_command(
            "module load torc;",
            "~/work",
            "torc-dash --standalone",
            "/tmp/x.sock",
            false,
        );
        assert!(cmd.starts_with("bash -lc '"));
        assert!(
            cmd.contains("cd ~/work || exit 1; module load torc; torc-dash --standalone --socket")
        );
        assert!(!cmd.contains('\n') && !cmd.contains('!'));
        // The embedded single quotes from `trap` must be escaped for the outer quoting.
        assert!(cmd.contains(r"trap '\''rm -f"));
        assert!(!cmd.contains("TORC_PASSWORD"));
        let cmd = remote_command("", "", "torc-dash", "/tmp/x.sock", true);
        assert!(!cmd.contains('\n') && !cmd.contains('!'));
    }

    /// Runs the real remote script: the login arrives on stdin, verbatim, and a blank user name
    /// leaves the existing TORC_USERNAME alone.
    #[cfg(unix)]
    #[test]
    fn remote_command_reads_login_from_stdin() {
        let socket = std::env::temp_dir().join(format!("torc-desktop-test-{}", random_hex()));
        let cmd = remote_command(
            "",
            "",
            r#"sh -c 'printf "got=%s=%s=" "$TORC_USERNAME" "$TORC_PASSWORD"' x"#,
            &socket.to_string_lossy(),
            true,
        );
        let mut child = Command::new("sh")
            .args(["-c", &cmd])
            .env("TORC_USERNAME", "kept")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"\n p'\"$HOME \\n`id`\n").unwrap();
        // Closing stdin stops the command (the watcher), so read its output first.
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        drop(stdin);
        child.wait().unwrap();
        assert!(out.contains("got=kept= p'\"$HOME \\n`id`="), "{out}");
    }

    /// The local command line applies the entered login over what the profile exported.
    #[cfg(unix)]
    #[test]
    fn local_login_wins_over_profile() {
        let script = format!(
            "{LOGIN_SH}printf '%s=%s=%s' \"$TORC_USERNAME\" \"$TORC_PASSWORD\" \"$DESKTOP_TORC_PASSWORD\""
        );
        let out = Command::new("/bin/sh")
            .args(["-c", &script])
            .env("TORC_USERNAME", "from-profile")
            .env("TORC_PASSWORD", "from-profile")
            .env("DESKTOP_TORC_PASSWORD", "p'\"$HOME `id`")
            .env_remove("DESKTOP_TORC_USERNAME")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "from-profile=p'\"$HOME `id`="
        );
    }

    #[test]
    fn split_needs_one_shared_server() {
        let args = |standalone, url: &str| ConnectArgs {
            mode: "ssh".into(),
            host: String::new(),
            setup: String::new(),
            command: String::new(),
            standalone,
            server_url: url.into(),
            workdir: String::new(),
            split: true,
            username: String::new(),
            password: String::new(),
        };
        let err = |standalone, url| check_split(&args(standalone, url)).unwrap_err();
        assert!(err(true, "").contains("private torc-server"));
        assert!(err(false, " ").starts_with("Enter the torc-server URL"));
        for url in [
            "http://localhost:8080/torc-service/v1",
            "http://127.0.0.1:1",
            "http://[::1]:1",
        ] {
            assert!(err(false, url).contains("different machine"), "{url}");
        }
        // .invalid never resolves (RFC 6761).
        assert!(err(false, "https://torc.invalid/torc-service/v1").contains("cannot reach"));
    }

    #[test]
    fn login_by_choice() {
        let args = |standalone, username: &str, password: &str| ConnectArgs {
            mode: "ssh".into(),
            host: String::new(),
            setup: String::new(),
            command: String::new(),
            standalone,
            server_url: String::new(),
            workdir: String::new(),
            split: false,
            username: username.into(),
            password: password.into(),
        };
        assert!(args(false, " ", "").login().unwrap().is_empty());
        assert!(args(true, "u", "p").login().unwrap().is_empty());
        assert_eq!(
            args(false, " u ", " p ").login().unwrap(),
            [("TORC_USERNAME", "u"), ("TORC_PASSWORD", " p ")]
        );
        assert!(args(false, "u", "a\nb").login().is_err());
    }

    #[test]
    fn work_dir_resolves_against_home() {
        let home = || Some(std::path::PathBuf::from("/h"));
        let r = |h, w| resolve_work_dir(h, w).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(r(home(), " "), Some("/h".into()));
        assert_eq!(r(home(), "~"), Some("/h".into()));
        assert_eq!(r(home(), "~/work"), Some("/h/work".into()));
        assert_eq!(r(home(), "~\\work"), Some("/h/work".into()));
        assert_eq!(r(home(), "work"), Some("/h/work".into()));
        assert_eq!(r(home(), "/scratch/x"), Some("/scratch/x".into()));
        assert_eq!(r(None, ""), None);
        assert_eq!(r(None, "/scratch/x"), Some("/scratch/x".into()));
    }

    #[test]
    fn server_flags_by_choice() {
        let args = |standalone, url: &str| ConnectArgs {
            mode: "ssh".into(),
            host: String::new(),
            setup: String::new(),
            command: String::new(),
            standalone,
            server_url: url.into(),
            workdir: String::new(),
            split: false,
            username: String::new(),
            password: String::new(),
        };
        let db = || Ok("DB".to_string());
        assert_eq!(server_flags(&args(false, " "), sh_quote, db).unwrap(), "");
        assert_eq!(
            server_flags(&args(false, "https://h/torc-service/v1"), sh_quote, db).unwrap(),
            " --api-url 'https://h/torc-service/v1'"
        );
        assert!(server_flags(&args(false, "h; rm -rf ~"), sh_quote, db).is_err());
        assert_eq!(
            server_flags(&args(true, "ignored"), sh_quote, db).unwrap(),
            " --standalone --server-host 127.0.0.1 --database DB"
        );
    }

    #[test]
    fn stable_port_is_fixed_per_target() {
        assert_eq!(stable_port("user@kl3"), stable_port("user@kl3"));
        assert_ne!(stable_port("user@kl3"), stable_port("local"));
        assert!((20000..30000).contains(&stable_port("")));
    }

    #[test]
    fn reported_port_parses_dash_log_line() {
        let line = "\x1b[32m INFO\x1b[0m torc_dash: Dashboard available at http://127.0.0.1:54321";
        assert_eq!(reported_port(line), Some(54321));
        assert_eq!(
            reported_port("Dashboard available at unix:/tmp/x.sock"),
            None
        );
        assert_eq!(
            reported_port("Dashboard available at http://127.0.0.1:0"),
            None
        );
    }
}

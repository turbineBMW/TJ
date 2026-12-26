//! Opt-in host. The HTTP runtime never touches GPUI entities.
use crate::{store, workspace::Workspace};
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use gpui_kit::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        net::UnixDatagram,
    },
    path::PathBuf,
};

fn location() -> PathBuf {
    std::env::var_os("TJ_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| store::home_dir().join(".local/state/tj"))
        .join("remote")
}
fn directory() -> Result<PathBuf> {
    let dir = location();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    Ok(dir)
}
fn digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token))
}
fn authorized(dir: &std::path::Path, token: &str) -> bool {
    let Some((id, _)) = token.split_once('.') else { return false };
    uuid::Uuid::parse_str(id).is_ok() && fs::read_to_string(dir.join(id)).is_ok_and(|s| s == digest(token))
}
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Pairing {
    code: String,
    expires: Option<Instant>,
    remaining: u8,
    device: Option<String>,
}

impl Pairing {
    fn begin(&mut self, now: Instant) -> String {
        // The first 32 bits of a UUIDv4 are random (the version bits come later).
        let random = u32::from_be_bytes(uuid::Uuid::new_v4().as_bytes()[..4].try_into().unwrap());
        self.code = format!("{:06}", random % 1_000_000);
        self.expires = Some(now + Duration::from_secs(30));
        self.remaining = 5;
        self.device = None;
        self.code.clone()
    }
    fn accept(&mut self, input: &str, now: Instant) -> bool {
        if self.remaining == 0 || self.expires.is_none_or(|end| now >= end) {
            return false;
        }
        self.remaining -= 1;
        if input != self.code {
            return false;
        }
        self.remaining = 0;
        true
    }
}
static PAIRING: Mutex<Option<Pairing>> = Mutex::new(None);

pub fn start_pairing() -> Result<String> {
    let mut guard = PAIRING.lock().unwrap();
    let p = guard.as_mut().ok_or_else(|| anyhow::anyhow!("Start the TJ host service and reopen TJ first."))?;
    Ok(p.begin(Instant::now()))
}
pub fn pairing_status() -> (String, bool) {
    let guard = PAIRING.lock().unwrap();
    let Some(p) = guard.as_ref() else { return ("Host inactive. Start tj-host.service first.".into(), false) };
    if let Some(id) = &p.device {
        return (format!("Paired · Device ID {id}"), false);
    }
    if let Some(end) = p.expires {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || p.remaining == 0 {
            return ("Code expired or locked. Start again.".into(), false);
        }
        return (format!("{}   ·   {}s", p.code, left.as_secs() + 1), true);
    }
    ("Enter this address on your phone, then start pairing.".into(), false)
}
/// The live pairing code, while one can still be used.
pub fn pairing_code() -> Option<String> {
    let guard = PAIRING.lock().unwrap();
    let p = guard.as_ref()?;
    let live = p.device.is_none() && p.remaining > 0 && p.expires.is_some_and(|end| Instant::now() < end);
    live.then(|| p.code.clone())
}

/// What the pairing QR code holds. Scanning it opens TJ on the phone with the address and
/// code filled in; the phone still asks for a biometric or PIN before pairing.
pub fn pairing_link(address: &str, code: &str) -> String {
    format!("tj://pair?host={address}&code={code}")
}

/// A QR code for `text`: its width in modules and whether each module is dark, row by row.
pub fn qr(text: &str) -> Option<(usize, Vec<bool>)> {
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::M).ok()?;
    Some((code.width(), code.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect()))
}

/// Draws a QR code with half blocks and explicit black and white, so it scans on light and
/// dark terminals alike. Each character covers two rows; a four-module quiet zone surrounds it.
fn terminal_qr(width: usize, dark: &[bool]) -> String {
    let quiet = 4;
    let side = width + 2 * quiet;
    let at = |x: usize, y: usize| {
        x >= quiet && y >= quiet && x < width + quiet && y < width + quiet && dark[(y - quiet) * width + x - quiet]
    };
    let mut out = String::new();
    for y in (0..side).step_by(2) {
        for x in 0..side {
            let (top, bottom) = (at(x, y), y + 1 < side && at(x, y + 1));
            let fg = if top { 30 } else { 97 };
            let bg = if bottom { 40 } else { 107 };
            out.push_str(&format!("\x1b[{fg};{bg}m▀"));
        }
        out.push_str("\x1b[0m\n");
    }
    out
}

pub fn serve_address() -> Option<String> {
    let output = std::process::Command::new("tailscale").args(["serve", "status", "--json"]).output().ok()?;
    let status: Value = serde_json::from_slice(&output.stdout).ok()?;
    let port = std::env::var("TJ_PORT").unwrap_or_else(|_| "48732".into());
    let target = format!("http://127.0.0.1:{port}");
    status["Web"]
        .as_object()?
        .iter()
        .find_map(|(name, route)| (route["Handlers"]["/"]["Proxy"] == target).then(|| name.clone()))
}
pub fn pair_cli() -> Result<()> {
    let dir = directory()?;
    let temp = tempfile::tempdir_in(&dir)?;
    let socket = UnixDatagram::bind(temp.path().join("reply"))?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.send_to(b"pair", dir.join("desktop.sock"))?;
    let mut buf = [0; 6];
    ensure!(socket.recv(&mut buf)? == 6, "Pairing unavailable");
    let code = std::str::from_utf8(&buf)?;
    if let Some((width, dark)) = serve_address().and_then(|address| qr(&pairing_link(&address, code))) {
        print!("{}", terminal_qr(width, &dark));
        println!("Scan this with the phone's camera or the Scan button in TJ.");
    }
    println!("Pairing code {code} (30 seconds)");
    Ok(())
}
pub fn revoke(id: &str) -> Result<()> {
    uuid::Uuid::parse_str(id)?;
    fs::remove_file(directory()?.join(id))?;
    Ok(())
}
fn issue() -> Result<(String, String)> {
    let id = store::new_id();
    let token = format!("{id}.{}{}", store::new_id(), store::new_id());
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory()?.join(&id))?
        .write_all(digest(&token).as_bytes())?;
    Ok((id, token))
}

async fn exchange(
    Json(body): Json<Value>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], Json<Value>), StatusCode> {
    let mut guard = PAIRING.lock().unwrap();
    let p = guard.as_mut().ok_or(StatusCode::FORBIDDEN)?;
    if !p.accept(body["code"].as_str().unwrap_or_default(), Instant::now()) {
        return Err(StatusCode::FORBIDDEN);
    }
    let (id, key) = issue().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    p.device = Some(id);
    Ok(([(axum::http::header::CACHE_CONTROL, "no-store")], Json(json!({"key":key}))))
}
type Reply = tokio::sync::oneshot::Sender<Value>;
enum Event {
    Request(String, Value, Reply),
    Show(String),
    Detach,
}
type Sender = smol::channel::Sender<Event>;

async fn api(State(tx): State<Sender>, headers: HeaderMap, Json(body): Json<Value>) -> Result<Json<Value>, StatusCode> {
    let key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !authorized(&directory().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?, key) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let (reply, rx) = tokio::sync::oneshot::channel();
    tx.try_send(Event::Request(key.into(), body, reply)).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    rx.await.map(Json).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

pub fn desktop(detach: bool) -> bool {
    let dir = location();
    let Ok(socket) = UnixDatagram::unbound() else { return false };
    let display = if detach {
        "detach".to_owned()
    } else {
        format!("show {}", std::env::var("WAYLAND_DISPLAY").unwrap_or_default())
    };
    socket.send_to(display.as_bytes(), dir.join("desktop.sock")).is_ok()
}

/// Whether this process is the host service.
pub fn is_host() -> bool {
    PAIRING.lock().unwrap().is_some()
}

/// Start the host service again with `binary`, then open its window. systemd runs this as a unit
/// of its own: anything the host starts itself ends with it, and a new TJ started before the
/// host is gone would only ask the old one for a window.
fn host_restart(binary: &std::path::Path, display: &str) -> std::process::Command {
    let mut command = std::process::Command::new("systemd-run");
    command.args(["--user", "--collect", "--quiet"]);
    if !display.is_empty() {
        command.arg(format!("--setenv=WAYLAND_DISPLAY={display}"));
    }
    command.args(["sh", "-c", "systemctl --user restart tj-host.service && exec \"$0\""]).arg(binary);
    command
}

/// Have systemd restart the host this process is, and show its window again.
pub fn restart_host(binary: &std::path::Path) -> Result<()> {
    let status = host_restart(binary, &std::env::var("WAYLAND_DISPLAY").unwrap_or_default()).status()?;
    ensure!(status.success(), "systemd-run failed ({status})");
    Ok(())
}

/// Plain `tj` from the installed binary: start the host service when it isn't running, then ask
/// it for a window, so the session stays reachable from the phone after the window closes.
/// Installs the user unit the first time. Returns false to run standalone instead: for other
/// binaries (development builds), isolated test homes, a standalone TJ already running (a host
/// beside it would write the same sessions), or a service that won't start.
pub fn autostart() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let installed = store::home_dir().join(".local/bin/tj");
    if std::env::var_os("TJ_HOME").is_some() || installed.canonicalize().ok().as_ref() != Some(&exe) {
        return false;
    }
    // A window closed just before this launch may still be shutting down.
    if (0..30).all(|_| {
        standalone_running(&exe) && {
            std::thread::sleep(Duration::from_millis(100));
            true
        }
    }) {
        return false;
    }
    if let Err(e) = install_unit() {
        eprintln!("TJ host unit: {e:#}");
        return false;
    }
    if !systemctl(&["start", "tj-host.service"]) {
        return false;
    }
    // The host binds its socket before anything else, so it answers within a moment.
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if desktop(false) {
            return true;
        }
    }
    // Don't leave a host that may still come up beside the standalone window opening now.
    systemctl(&["stop", "tj-host.service"]);
    eprintln!("TJ host didn't start, so TJ runs without it. See systemctl --user status tj-host.service");
    false
}

fn systemctl(args: &[&str]) -> bool {
    std::process::Command::new("systemctl").arg("--user").args(args).status().is_ok_and(|s| s.success())
}

/// Writes the user unit unless one is installed already (it may have been edited).
fn install_unit() -> Result<()> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| store::home_dir().join(".config"))
        .join("systemd/user");
    let path = dir.join("tj-host.service");
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    fs::write(&path, include_str!("../data/tj-host.service"))?;
    ensure!(systemctl(&["daemon-reload"]), "systemctl --user daemon-reload failed");
    Ok(())
}

/// Whether another TJ window runs without a host: the same binary, not the host or a helper.
fn standalone_running(exe: &std::path::Path) -> bool {
    let me = std::process::id().to_string();
    let Ok(entries) = fs::read_dir("/proc") else { return false };
    entries.flatten().any(|entry| {
        let pid = entry.path();
        // Only numeric entries are processes; /proc/self and /proc/thread-self are this one.
        let name = entry.file_name();
        if name == me.as_str() || !name.to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())) {
            return false;
        }
        // A binary replaced since it started reads as "… (deleted)".
        let same = fs::read_link(pid.join("exe"))
            .is_ok_and(|p| p == exe || p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) == exe.to_str());
        same && fs::read(pid.join("cmdline")).is_ok_and(|c| standalone_args(&c))
    })
}

/// Whether a TJ command line (NUL-separated) opens a window of its own rather than running the
/// host or a helper command.
fn standalone_args(cmdline: &[u8]) -> bool {
    let first = cmdline.split(|b| *b == 0).nth(1).unwrap_or_default();
    !matches!(first, b"host" | b"notes-mcp" | b"pair" | b"revoke" | b"detach")
}

pub struct Host {
    socket: UnixDatagram,
    listener: std::net::TcpListener,
}
impl Host {
    pub fn bind() -> Result<Self> {
        let port = std::env::var("TJ_PORT").unwrap_or_else(|_| "48732".into()).parse::<u16>()?;
        let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let path = directory()?.join("desktop.sock");
        if path.exists() {
            fs::remove_file(&path)?
        }
        Ok(Self { socket: UnixDatagram::bind(path)?, listener })
    }
    pub fn start(self, mut window: AnyWindowHandle, workspace: Entity<Workspace>, transparent: bool, cx: &mut App) {
        *PAIRING.lock().unwrap() = Some(Pairing::default());
        let (tx, rx) = smol::channel::bounded(32);
        let local = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 256];
            while let Ok((n, peer)) = self.socket.recv_from(&mut buf) {
                if &buf[..n] == b"pair" {
                    if let Some(path) = peer.as_pathname()
                        && let Ok(code) = start_pairing()
                    {
                        let _ = self.socket.send_to(code.as_bytes(), path);
                    }
                    continue;
                }
                let message = String::from_utf8_lossy(&buf[..n]);
                let event = match message.as_ref() {
                    "detach" => Event::Detach,
                    other if other.starts_with("show ") => Event::Show(other[5..].to_owned()),
                    _ => continue,
                };
                if local.send_blocking(event).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let app = Router::new().route("/v1", post(api)).route("/v1/pair", post(exchange)).with_state(tx);
                axum::serve(tokio::net::TcpListener::from_std(self.listener).unwrap(), app).await.unwrap();
            })
        });
        let closed = smol::channel::unbounded();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                let _ = closed.0.try_send(());
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            let mut commands = Commands::default();
            loop {
                let event = smol::future::race(async { rx.recv().await.ok() }, async {
                    let _ = closed.1.recv().await;
                    None
                })
                .await;
                let display = cx.update(|cx| cx.graphical_environment().is_some());
                let mode = match event {
                    Some(Event::Request(key, body, reply)) => {
                        if reply.is_closed() {
                            continue;
                        }
                        if matches!(body["op"].as_str(), Some("diff" | "prs" | "pr")) {
                            let project = cx.update(|cx| workspace.read(cx).mobile_project(&body));
                            let epoch = commands.epoch.clone();
                            cx.background_executor()
                                .spawn(async move {
                                    let result = project.and_then(|p| review(&p, &body));
                                    let response = match result {
                                        Ok(data) => json!({"epoch":epoch,"data":data}),
                                        Err(e) => json!({"error":e.to_string()}),
                                    };
                                    let _ = reply.send(response);
                                })
                                .detach();
                            continue;
                        }
                        if crate::mobile_github::handles(body["op"].as_str().unwrap_or_default()) {
                            github_request(&mut commands, &key, body, reply, window, &workspace, cx);
                            continue;
                        }
                        let result = cx
                            .update(|cx| {
                                window.update(cx, |_, win, cx| {
                                    ensure!(authorized(&directory()?, &key), "Device revoked");
                                    commands.validate(&body)?;
                                    workspace.update(cx, |w, cx| w.mobile(&body, win, cx))
                                })
                            })
                            .and_then(|r| r);
                        let _ = reply.send(match result {
                            Ok(data) => json!({"epoch":commands.epoch,"data":data}),
                            Err(e) => json!({"error":e.to_string()}),
                        });
                        continue;
                    }
                    Some(Event::Detach) => {
                        if display {
                            cx.update(|cx| {
                                let _ = window.update(cx, |_, w, _| w.remove_window());
                            });
                        }
                        continue;
                    }
                    Some(Event::Show(name)) => {
                        if display {
                            cx.update(|cx| {
                                let _ = window.update(cx, |_, w, cx| {
                                    w.activate_window();
                                    cx.activate(true)
                                });
                            });
                            continue;
                        }
                        cx.update(|cx| {
                            let _ = window.update(cx, |_, w, _| w.remove_window());
                        });
                        let mut env = GraphicalEnvironment::detect();
                        if !name.is_empty() {
                            env.wayland_display = Some(name.into())
                        }
                        WindowingRequest::Windowed(env)
                    }
                    None if display => WindowingRequest::Headless,
                    None => continue,
                };
                if let Err(e) = cx.update(|cx| cx.request_windowing(mode)).await {
                    eprintln!("TJ window switch: {e}")
                }
                window = cx.update(|cx| {
                    let visible = cx.graphical_environment().is_some();
                    let h = crate::open_workspace(transparent, cx, |win, cx| {
                        workspace.update(cx, |w, cx| w.reattach(win, visible, cx));
                        workspace.clone()
                    })
                    .0;
                    if visible {
                        cx.activate(true)
                    }
                    h
                });
                while closed.1.try_recv().is_ok() {}
            }
        })
        .detach();
    }
}

struct Commands {
    epoch: String,
    seen: std::collections::HashSet<String>,
}
impl Default for Commands {
    fn default() -> Self {
        Self { epoch: store::new_id(), seen: Default::default() }
    }
}
impl Commands {
    fn validate(&mut self, b: &Value) -> Result<()> {
        let op = b["op"].as_str().unwrap_or_default();
        if matches!(op, "snapshot" | "terminal" | "notes" | "diff" | "prs" | "pr")
            || crate::workspace::mobile_notebook_read(op)
            || crate::mobile_github::is_read(op)
        {
            return Ok(());
        }
        ensure!(b["epoch"] == self.epoch, "Host restarted. Refresh before retrying.");
        let id = b["id"].as_str().unwrap_or_default();
        uuid::Uuid::parse_str(id)?;
        ensure!(self.seen.insert(id.into()), "Command already received. Check the thread.");
        if self.seen.len() >= 10000 {
            *self = Self::default()
        }
        Ok(())
    }
}

/// A phone's GitHub request: checked and prepared on the UI thread, run in the background, and
/// for a Fix prompt or tracked pull requests finished on the UI thread again.
fn github_request(
    commands: &mut Commands,
    key: &str,
    body: Value,
    reply: Reply,
    window: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    cx: &mut AsyncApp,
) {
    use crate::mobile_github::Done;
    let prepared = cx.update(|cx| -> Result<_> {
        ensure!(authorized(&directory()?, key), "Device revoked");
        commands.validate(&body)?;
        workspace.update(cx, |w, cx| w.mobile_github_prepare(&body, cx))
    });
    let (project, tracked) = match prepared {
        Ok(prepared) => prepared,
        Err(e) => {
            let _ = reply.send(json!({"error":e.to_string()}));
            return;
        }
    };
    let (epoch, workspace) = (commands.epoch.clone(), workspace.clone());
    cx.spawn(async move |cx| {
        let request = body.clone();
        let done =
            cx.background_executor().spawn(async move { crate::mobile_github::run(&project, tracked, &request) }).await;
        let result = done.and_then(|done| match done {
            Done::Data(data) => Ok(data),
            Done::Send(text) => cx
                .update(|cx| {
                    window
                        .update(cx, |_, win, cx| workspace.update(cx, |w, cx| w.mobile_send_fix(&body, &text, win, cx)))
                })
                .and_then(|r| r),
            Done::Tracked(results) => {
                cx.update(|cx| workspace.update(cx, |w, cx| w.mobile_tracked_apply(&body, results, cx)))
            }
        });
        let _ = reply.send(match result {
            Ok(data) => json!({"epoch":epoch,"data":data}),
            Err(e) => json!({"error":format!("{e:#}")}),
        });
    })
    .detach();
}

// Git and GitHub can block on disk, credentials or the network. Never run them on the UI thread.
fn review(project: &store::Project, b: &Value) -> Result<Value> {
    use crate::{changes, github};
    use anyhow::Context as _;
    if b["op"] == "diff" {
        let changes = changes::collect(&project.path)?;
        ensure!(changes.is_repo, "Not a Git checkout");
        let files = changes
            .files
            .into_iter()
            .map(|f| json!({"title":format!("{}  +{} −{}",f.path,f.additions,f.deletions),"body":f.patch}))
            .collect::<Vec<_>>();
        return Ok(json!({"items":files}));
    }
    let remote = github::remote(&project.path)?.context("No GitHub remote")?;
    let token = match &project.github_account {
        Some(login) => github::token(login)?,
        None => github::pick_account(&github::accounts()?, &remote)?.1,
    };
    if b["op"] == "pr" {
        let pr = github::pull_request(&token, &remote, b["number"].as_u64().context("Missing PR number")?)?;
        return Ok(json!({"items":[{"title":pr.pr.title,"body":pr.body},{"title":pr.merge_state,"body":pr.patch}]}));
    }
    let items=github::pull_requests(&token,&remote,github::PrFilter::Open)?.into_iter().map(|pr|{
        json!({"title":format!("#{} {}",pr.number,pr.title),"number":pr.number,"body":format!("{} • +{} −{} {}",pr.author,pr.additions,pr.deletions,pr.review_decision)})
    }).collect::<Vec<_>>();
    Ok(json!({"items":items}))
}

#[cfg(test)]
mod tests {
    use super::{Commands, authorized, digest, fs, json, store};
    #[test]
    fn commands_are_single_use_and_bound_to_host_lifetime() {
        let mut c = Commands::default();
        let b = json!({"op":"send","id":store::new_id(),"epoch":c.epoch});
        c.validate(&b).unwrap();
        assert!(c.validate(&b).is_err());
        assert!(Commands::default().validate(&b).is_err());
    }
    #[test]
    fn codes_are_short_lived_single_use_and_attempt_limited() {
        let now = std::time::Instant::now();
        let mut p = super::Pairing::default();
        assert!(!p.accept("", now));
        let code = p.begin(now);
        assert_eq!(code.len(), 6);
        assert!(!p.accept(&code, now + std::time::Duration::from_secs(30)));
        let code = p.begin(now);
        for _ in 0..5 {
            assert!(!p.accept("wrong", now));
        }
        assert!(!p.accept(&code, now));
        let code = p.begin(now);
        assert!(p.accept(&code, now));
        assert!(!p.accept(&code, now));
    }
    #[test]
    fn pairing_link_fits_a_small_qr_code() {
        let link = super::pairing_link("laptop.example-tailnet.ts.net:8443", "012345");
        assert_eq!(link, "tj://pair?host=laptop.example-tailnet.ts.net:8443&code=012345");
        let (width, dark) = super::qr(&link).unwrap();
        assert_eq!(dark.len(), width * width);
        // Version 4 or smaller, so each module stays large enough to scan from a screen.
        assert!(width <= 33, "{width}");
        let text = super::terminal_qr(width, &dark);
        assert_eq!(text.lines().count(), (width + 8).div_ceil(2));
    }
    #[test]
    fn only_window_command_lines_count_as_standalone() {
        assert!(super::standalone_args(b"/home/u/.local/bin/tj\0"));
        assert!(super::standalone_args(b"tj\0--project\0/tmp\0"));
        assert!(super::standalone_args(b"tj"));
        for helper in ["host", "notes-mcp", "pair", "revoke", "detach"] {
            assert!(!super::standalone_args(format!("tj\0{helper}\0").as_bytes()), "{helper}");
        }
    }
    #[test]
    fn the_host_is_restarted_from_outside_its_service() {
        let command = super::host_restart(std::path::Path::new("/home/u/my bin/tj"), "wayland-1");
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(command.get_program(), "systemd-run");
        assert_eq!(args[3..6], ["--setenv=WAYLAND_DISPLAY=wayland-1", "sh", "-c"]);
        assert!(args[6].starts_with("systemctl --user restart tj-host.service"));
        assert_eq!(args[7], "/home/u/my bin/tj", "its path is an argument, not part of the script");
    }
    #[test]
    fn this_process_is_not_another_standalone_window() {
        // Nothing else runs this test binary, so only this process (and its /proc/self and
        // /proc/thread-self aliases) could match.
        assert!(!super::standalone_running(&std::env::current_exe().unwrap()));
    }
    #[test]
    fn revoked_keys_fail() {
        let dir = tempfile::tempdir().unwrap();
        let id = store::new_id();
        let key = format!("{id}.secret");
        let path = dir.path().join(&id);
        fs::write(&path, digest(&key)).unwrap();
        assert!(authorized(dir.path(), &key));
        assert!(!authorized(dir.path(), &format!("{id}.other")));
        fs::remove_file(path).unwrap();
        assert!(!authorized(dir.path(), &key));
    }
}

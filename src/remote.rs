//! Opt-in host: answers phones through the relay. The network runtime never touches GPUI entities.
use crate::{
    relay::{self, Side},
    store,
    workspace::Workspace,
};
use anyhow::{Context as _, Result, ensure};
use gpui_kit::*;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        net::UnixDatagram,
    },
    path::PathBuf,
    rc::Rc,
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
/// The secret shared with a paired phone. Files from before the relay hold a digest instead,
/// without the prefix; those phones have to pair again.
fn secret(dir: &std::path::Path, id: &str) -> Option<String> {
    uuid::Uuid::parse_str(id).ok()?;
    fs::read_to_string(dir.join(id)).ok()?.strip_prefix("tj1 ").map(str::to_owned)
}
fn authorized(dir: &std::path::Path, id: &str) -> bool {
    secret(dir, id).is_some()
}
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long a pairing code works.
const PAIRING_TIME: Duration = Duration::from_secs(60);

/// A pairing under way. The secret goes from this screen to the phone's camera and never
/// through the relay, and works once.
#[derive(Default)]
struct Pairing {
    secret: Option<(String, Instant)>,
    device: Option<String>,
}

impl Pairing {
    fn begin(&mut self, now: Instant) -> String {
        let secret = store::new_id().replace('-', "");
        *self = Self { secret: Some((secret.clone(), now + PAIRING_TIME)), device: None };
        secret
    }
    fn live(&self, now: Instant) -> Option<&str> {
        self.secret.as_ref().filter(|(_, end)| now < *end).map(|(secret, _)| secret.as_str())
    }
    /// The secret, if it opens `sealed`. It's then used up.
    fn accept(&mut self, sealed: &[u8], now: Instant) -> Option<String> {
        relay::open(self.live(now)?, Side::Request, &PAIRING_ID, sealed)?;
        self.secret.take().map(|(secret, _)| secret)
    }
}
/// The device ID in a request to pair, before the phone has one.
const PAIRING_ID: [u8; 16] = [0; 16];
static PAIRING: Mutex<Option<Pairing>> = Mutex::new(None);

pub fn start_pairing() -> Result<()> {
    let mut guard = PAIRING.lock().unwrap();
    let p = guard.as_mut().ok_or_else(|| anyhow::anyhow!("Start the TJ host service and reopen TJ first."))?;
    p.begin(Instant::now());
    Ok(())
}
pub fn pairing_status() -> (String, bool) {
    let guard = PAIRING.lock().unwrap();
    let Some(p) = guard.as_ref() else { return ("Host inactive. Start tj-host.service first.".into(), false) };
    if let Some(id) = &p.device {
        return (format!("Paired · Device ID {id}"), false);
    }
    if let Some((_, end)) = &p.secret {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return ("Code expired. Start again.".into(), false);
        }
        return (format!("Scan the code within {}s", left.as_secs() + 1), true);
    }
    (String::new(), false)
}
/// What the pairing QR code holds, while the relay is connected and the code can still be used.
/// Scanning it opens TJ on the phone, which still asks for a biometric or PIN before pairing.
pub fn pairing_link() -> Option<String> {
    let guard = PAIRING.lock().unwrap();
    Some(link(&relay::address()?, guard.as_ref()?.live(Instant::now())?))
}
fn link(address: &str, secret: &str) -> String {
    format!("tj://pair?host={address}&key={secret}")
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

pub fn pair_cli() -> Result<()> {
    let dir = directory()?;
    let temp = tempfile::tempdir_in(&dir)?;
    let socket = UnixDatagram::bind(temp.path().join("reply"))?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.send_to(b"pair", dir.join("desktop.sock")).context("TJ host unavailable. Start tj-host.service first.")?;
    let mut buf = [0; 1024];
    let length = socket.recv(&mut buf)?;
    let link = std::str::from_utf8(&buf[..length])?;
    ensure!(link.starts_with("tj://"), "{link}");
    if let Some((width, dark)) = qr(link) {
        print!("{}", terminal_qr(width, &dark));
    }
    println!("Scan this with the Scan button in TJ on the phone, or paste this link there:");
    println!("{link}");
    println!("It works once, for {} seconds.", PAIRING_TIME.as_secs());
    Ok(())
}
pub fn revoke(id: &str) -> Result<()> {
    uuid::Uuid::parse_str(id)?;
    fs::remove_file(directory()?.join(id))?;
    Ok(())
}
fn issue() -> Result<(String, String)> {
    let id = store::new_id();
    let secret = format!("{}{}", store::new_id(), store::new_id()).replace('-', "");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(directory()?.join(&id))?
        .write_all(format!("tj1 {secret}").as_bytes())?;
    Ok((id, secret))
}

/// A refusal the relay turns into an HTTP status for the phone.
#[derive(Clone, Copy)]
enum Refusal {
    Device = 1,
    Pairing = 2,
    Unavailable = 3,
}

/// Answers one frame from the relay: a version byte, the phone's device ID (16 bytes) and the
/// sealed request. The answer is a zero and the sealed reply, or a [`Refusal`].
pub async fn answer(frame: &[u8], requests: &Sender) -> Vec<u8> {
    match reply(frame, requests).await {
        Ok(sealed) => [&[0], &sealed[..]].concat(),
        Err(refusal) => vec![refusal as u8],
    }
}

async fn reply(frame: &[u8], requests: &Sender) -> Result<Vec<u8>, Refusal> {
    let (id, sealed) = match frame {
        [1, rest @ ..] => rest.split_first_chunk::<16>().ok_or(Refusal::Device)?,
        _ => return Err(Refusal::Device),
    };
    let nonce = sealed.get(..relay::NONCE).ok_or(Refusal::Device)?;
    if *id == PAIRING_ID {
        let mut guard = PAIRING.lock().unwrap();
        let pairing = guard.as_mut().ok_or(Refusal::Pairing)?;
        let once = pairing.accept(sealed, Instant::now()).ok_or(Refusal::Pairing)?;
        let (id, secret) = issue().map_err(|_| Refusal::Unavailable)?;
        let text = json!({"key": format!("{id}.{secret}")}).to_string();
        pairing.device = Some(id);
        return Ok(relay::seal(&once, Side::Reply, nonce, text.as_bytes()));
    }
    let device = uuid::Uuid::from_bytes(*id).simple().to_string();
    let secret = directory().ok().and_then(|dir| secret(&dir, &device)).ok_or(Refusal::Device)?;
    let text = relay::open(&secret, Side::Request, id, sealed).ok_or(Refusal::Device)?;
    let body: Value = serde_json::from_slice(&text).map_err(|_| Refusal::Device)?;
    let compress = body["z"] == 1;
    let (tx, rx) = tokio::sync::oneshot::channel();
    requests.try_send(Event::Request(device, body, tx)).map_err(|_| Refusal::Unavailable)?;
    let value = rx.await.map_err(|_| Refusal::Unavailable)?;
    Ok(relay::seal(&secret, Side::Reply, nonce, &crate::mobile_sync::pack(&value, compress)))
}
pub type Reply = tokio::sync::oneshot::Sender<Value>;
pub enum Event {
    Request(String, Value, Reply),
    Show(String),
    Detach,
}
pub type Sender = smol::channel::Sender<Event>;

/// Send the running host a message; whether there is one.
pub fn tell_host(message: &str) -> bool {
    UnixDatagram::unbound().is_ok_and(|s| s.send_to(message.as_bytes(), location().join("desktop.sock")).is_ok())
}

pub fn desktop(detach: bool) -> bool {
    let display = if detach {
        "detach".to_owned()
    } else {
        format!("show {}", std::env::var("WAYLAND_DISPLAY").unwrap_or_default())
    };
    tell_host(&display)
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

/// The unit as TJ first installed it, without the limit on core dumps.
fn first_unit(unit: &str) -> String {
    let (before, after) = unit.split_once("# A core dump").expect("the unit limits core dumps");
    format!("{before}{}", after.split_once("LimitCORE=0:infinity\n").expect("the unit limits core dumps").1)
}

/// Writes the user unit unless one is installed already that isn't TJ's own first one (it may
/// have been edited).
fn install_unit() -> Result<()> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| store::home_dir().join(".config"))
        .join("systemd/user");
    let path = dir.join("tj-host.service");
    let unit = include_str!("../data/tj-host.service");
    if fs::read_to_string(&path).map_or(path.exists(), |installed| installed != first_unit(unit)) {
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    fs::write(&path, unit)?;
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
    !matches!(first, b"host" | b"notes-mcp" | b"relay" | b"pair" | b"revoke" | b"detach")
}

pub struct Host {
    socket: UnixDatagram,
}
impl Host {
    pub fn bind() -> Result<Self> {
        // Two hosts would write the same sessions.
        ensure!(!tell_host("hello"), "TJ's host is already running");
        let path = directory()?.join("desktop.sock");
        if path.exists() {
            fs::remove_file(&path)?
        }
        Ok(Self { socket: UnixDatagram::bind(path)? })
    }
    pub fn start(self, mut window: AnyWindowHandle, workspace: Entity<Workspace>, transparent: bool, cx: &mut App) {
        *PAIRING.lock().unwrap() = Some(Pairing::default());
        let (tx, rx) = smol::channel::bounded(32);
        let (reload, reloaded) = tokio::sync::watch::channel(0);
        let alerts = watch_alerts(&workspace, cx);
        watch_askpass(&workspace, cx);
        let local = tx.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 256];
            while let Ok((n, peer)) = self.socket.recv_from(&mut buf) {
                if &buf[..n] == b"pair" {
                    if let Some(path) = peer.as_pathname() {
                        let answer = start_pairing().and_then(|()| pairing_link().with_context(relay::status));
                        let text = answer.unwrap_or_else(|e| e.to_string());
                        let _ = self.socket.send_to(text.as_bytes(), path);
                    }
                    continue;
                }
                if &buf[..n] == b"relay" {
                    reload.send_modify(|n| *n += 1);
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
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            runtime.block_on(relay::run(reloaded, alerts, tx));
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
            let mut held = Held::default();
            // Waiting requests outlive a window, so they look up the latest.
            let shown = Rc::new(Cell::new(window));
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
                        if body["op"] == "askpass" {
                            let allowed = directory().and_then(|dir| {
                                ensure!(authorized(&dir, &key), "Device revoked");
                                commands.validate(&body)?;
                                cx.update(|cx| workspace.read(cx).mobile_answer(&body, cx))
                            });
                            let epoch = commands.epoch.clone();
                            cx.spawn(async move |cx| {
                                let answer = async move {
                                    let notice = allowed?;
                                    let passed = async move { crate::askpass::answer(&body) };
                                    cx.background_executor().spawn(passed).await?;
                                    cx.update(|cx| cx.show_system_notification(notice));
                                    anyhow::Ok(())
                                };
                                let _ = reply.send(match answer.await {
                                    Ok(()) => json!({"epoch":epoch,"data":{}}),
                                    Err(e) => json!({"error":e.to_string()}),
                                });
                            })
                            .detach();
                            continue;
                        }
                        if crate::mobile_github::handles(body["op"].as_str().unwrap_or_default()) {
                            github_request(&mut commands, &key, body, reply, window, &workspace, cx);
                            continue;
                        }
                        let waits = body["wait"]
                            .as_u64()
                            .filter(|_| matches!(body["op"].as_str(), Some("snapshot" | "terminal")));
                        if let Some(wait) = waits {
                            let wait = Duration::from_millis(wait).min(LONGEST_WAIT);
                            let replaced = held.replace(&key, &body);
                            let epoch = commands.epoch.clone();
                            hold(key, body, reply, epoch, wait, replaced, shown.clone(), workspace.clone(), cx);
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
                            .and_then(|r| r)
                            .map(|mut data| {
                                if !body["snap"].is_object() {
                                    return data;
                                }
                                // What the command changed, in the same round trip. In an update of
                                // its own, since a thread's changes reach the workspace after the first.
                                let mut look = body["snap"].clone();
                                look["op"] = json!("snapshot");
                                if let Some(thread) = data.get("thread") {
                                    // A new thread, which the phone has nothing of yet.
                                    look["thread"] = thread.clone();
                                    look["have_detail"] = Value::Null;
                                } else {
                                    look["thread"] = body["thread"].clone();
                                }
                                let snap = cx.update(|cx| {
                                    window
                                        .update(cx, |_, win, cx| workspace.update(cx, |w, cx| w.mobile(&look, win, cx)))
                                });
                                // The command is done either way.
                                if let Ok(Ok(snap)) = snap {
                                    data["snap"] = snap;
                                }
                                data
                            });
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
                shown.set(window);
                while closed.1.try_recv().is_ok() {}
            }
        })
        .detach();
    }
}

/// Keeps the workspace's list of open password prompts up to date.
fn watch_askpass(workspace: &Entity<Workspace>, cx: &mut App) {
    let (tx, rx) = smol::channel::unbounded();
    crate::askpass::watch(move |prompts| tx.send_blocking(prompts).is_ok());
    let workspace = workspace.clone();
    cx.spawn(async move |cx| {
        while let Ok(prompts) = rx.recv().await {
            cx.update(|cx| {
                workspace.update(cx, |w, cx| {
                    w.askpass = prompts;
                    cx.notify();
                })
            });
        }
    })
    .detach();
}

/// The threads that want the user, as the relay's status message, kept up to date.
fn watch_alerts(workspace: &Entity<Workspace>, cx: &mut App) -> tokio::sync::watch::Receiver<String> {
    let status =
        |workspace: &Entity<Workspace>, cx: &App| json!({"alerts": workspace.read(cx).mobile_alerts(cx)}).to_string();
    let (tx, rx) = tokio::sync::watch::channel(status(workspace, cx));
    let tx = std::rc::Rc::new(tx);
    let due = std::rc::Rc::new(std::cell::Cell::new(false));
    cx.observe(workspace, move |workspace, cx| {
        // The workspace changes many times a second during a turn.
        if due.replace(true) {
            return;
        }
        let (tx, due) = (tx.clone(), due.clone());
        cx.spawn(async move |cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            due.set(false);
            let now = cx.update(|cx| status(&workspace, cx));
            tx.send_if_modified(|old| {
                *old != now && {
                    *old = now;
                    true
                }
            });
        })
        .detach();
    })
    .detach();
    rx
}

/// The longest a phone may ask to be kept waiting. Well under the relay's limit.
const LONGEST_WAIT: Duration = Duration::from_secs(25);
/// Changes come in bursts, so a waiting phone is told about a few at once.
const SETTLE: Duration = Duration::from_millis(80);

/// The waiting requests, by phone and operation. A phone that has moved on can't take its old
/// request back through the relay, so its next one ends it.
#[derive(Default)]
struct Held(std::collections::HashMap<String, smol::channel::Sender<()>>);
impl Held {
    /// Ends the phone's earlier request and gives what will end this one.
    fn replace(&mut self, key: &str, b: &Value) -> smol::channel::Receiver<()> {
        self.0.retain(|_, held| !held.is_closed());
        let (held, replaced) = smol::channel::bounded(1);
        self.0.insert(format!("{key} {}", b["op"]), held);
        replaced
    }
}

/// Answers a snapshot or terminal request once there is something new to say, when its time is
/// up, or when the phone sends another.
#[allow(clippy::too_many_arguments)]
fn hold(
    key: String,
    body: Value,
    reply: Reply,
    epoch: String,
    wait: Duration,
    replaced: smol::channel::Receiver<()>,
    window: Rc<Cell<AnyWindowHandle>>,
    workspace: Entity<Workspace>,
    cx: &mut AsyncApp,
) {
    let end = Instant::now() + wait;
    cx.spawn(async move |cx| {
        let (changed, changes) = smol::channel::bounded(1);
        loop {
            // Looking and watching happen in one go, so no change falls between them.
            let (result, _watched) = cx.update(|cx| {
                let result = window.get().update(cx, |_, win, cx| {
                    // The phone may have been revoked while it waited.
                    ensure!(authorized(&directory()?, &key), "Device revoked");
                    workspace.update(cx, |w, cx| w.mobile(&body, win, cx))
                });
                let changed = changed.clone();
                let tell = move || {
                    let _ = changed.try_send(());
                };
                (result, Workspace::mobile_watch(&workspace, &body, tell, cx))
            });
            let now = Instant::now();
            let over = now >= end || replaced.is_closed();
            let answer = match result {
                Ok(Ok(data)) if over || crate::mobile_sync::news(&body, &data) => json!({"epoch":epoch,"data":data}),
                Ok(Ok(_)) => Value::Null,
                Ok(Err(e)) => json!({"error":e.to_string()}),
                // The desktop window is opening or closing. The next one is there in a moment.
                Err(_) if now < end + Duration::from_secs(5) => {
                    cx.background_executor().timer(Duration::from_millis(200)).await;
                    continue;
                }
                Err(e) => json!({"error":e.to_string()}),
            };
            if !answer.is_null() {
                let _ = reply.send(answer);
                return;
            }
            let time = cx.background_executor().timer(end.saturating_duration_since(now));
            let woken = smol::future::race(
                async {
                    let _ = changes.recv().await;
                },
                async {
                    let _ = replaced.recv().await;
                },
            );
            smol::future::race(woken, time).await;
            if Instant::now() < end && !replaced.is_closed() {
                cx.background_executor().timer(SETTLE).await;
                let _ = changes.try_recv();
            }
        }
    })
    .detach();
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
    use super::{Commands, PAIRING_ID, Side, authorized, fs, json, relay, store};
    #[test]
    fn commands_are_single_use_and_bound_to_host_lifetime() {
        let mut c = Commands::default();
        let b = json!({"op":"send","id":store::new_id(),"epoch":c.epoch});
        c.validate(&b).unwrap();
        assert!(c.validate(&b).is_err());
        assert!(Commands::default().validate(&b).is_err());
    }
    #[test]
    fn pairing_secrets_are_short_lived_and_single_use() {
        let now = std::time::Instant::now();
        let mut p = super::Pairing::default();
        let sealed = |secret: &str| relay::seal(secret, Side::Request, &PAIRING_ID, b"{}");
        assert!(p.accept(&sealed(""), now).is_none());
        let secret = p.begin(now);
        assert_eq!(secret.len(), 32);
        assert!(p.accept(&sealed(&secret), now + super::PAIRING_TIME).is_none());
        let old = std::mem::replace(&mut p.begin(now), secret);
        assert!(p.accept(&sealed("wrong"), now).is_none(), "a wrong guess doesn't use the secret up");
        assert!(p.accept(&sealed(&old), now).is_some());
        assert!(p.accept(&sealed(&old), now).is_none());
    }
    #[test]
    fn pairing_link_fits_a_small_qr_code() {
        let link = super::link("tj.example-domain.com/long-laptop", "0123456789abcdef0123456789abcdef");
        let (width, dark) = super::qr(&link).unwrap();
        assert_eq!(dark.len(), width * width);
        // Version 6 or smaller, so each module stays large enough to scan from a screen.
        assert!(width <= 41, "{width}");
        let text = super::terminal_qr(width, &dark);
        assert_eq!(text.lines().count(), (width + 8).div_ceil(2));
    }
    #[test]
    fn only_window_command_lines_count_as_standalone() {
        assert!(super::standalone_args(b"/home/u/.local/bin/tj\0"));
        assert!(super::standalone_args(b"tj\0--project\0/tmp\0"));
        assert!(super::standalone_args(b"tj"));
        for helper in ["host", "notes-mcp", "relay", "pair", "revoke", "detach"] {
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
    fn only_an_unedited_first_unit_is_replaced() {
        let first = super::first_unit(include_str!("../data/tj-host.service"));
        assert!(first.contains("UMask=0077\n\n[Install]") && !first.contains("Core"), "{first}");
    }
    #[test]
    fn revoked_and_older_keys_fail() {
        let dir = tempfile::tempdir().unwrap();
        let id = store::new_id();
        let path = dir.path().join(&id);
        fs::write(&path, "tj1 secret").unwrap();
        assert_eq!(super::secret(dir.path(), &id).unwrap(), "secret");
        assert!(!authorized(dir.path(), "../secret"));
        fs::write(&path, "0".repeat(64)).unwrap();
        assert!(!authorized(dir.path(), &id), "a digest from before the relay is no secret");
        fs::remove_file(path).unwrap();
        assert!(!authorized(dir.path(), &id));
    }
}

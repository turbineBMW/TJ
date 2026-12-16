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
    println!("Pairing code {} (30 seconds)", std::str::from_utf8(&buf)?);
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
        if matches!(b["op"].as_str(), Some("snapshot" | "terminal" | "notes")) {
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

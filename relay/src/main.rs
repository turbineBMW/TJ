//! Joins phones to the computers running TJ. Each computer dials out and holds one WebSocket
//! here; a phone's request goes down it and the reply comes back.
//!
//! Requests and replies are sealed between the phone and the computer, so this only sees which
//! computer they are for. In the clear it learns which threads want the user, and why: an
//! opaque thread ID and a kind such as "approval". It keeps that in memory. It writes nothing,
//! unless it may wake phones through Google: see [push].
//!
//! The reverse proxy in front checks client certificates and passes the subject on in
//! `X-Client-Subject`. A computer's name is its certificate's name, so none can pose as another.
//! Nothing but that proxy may reach this port.
mod push;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
    serve::ListenerExt,
};
use futures_util::{SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{Instant, timeout},
};

/// How often a computer is pinged, and how long it may stay silent before it counts as gone.
const PING: Duration = Duration::from_secs(30);
const SILENCE: Duration = Duration::from_secs(75);
/// A computer changing networks is back within this; only then are phones told it went offline.
const GRACE: Duration = Duration::from_secs(45);
/// Keeps a phone's alert stream open through NATs without waking its radio often.
const HEARTBEAT: Duration = Duration::from_secs(120);
/// A little over the longest a phone waits (a Git push).
const REPLY: Duration = Duration::from_secs(125);
const MAX_REQUEST: usize = 16 << 20;
const MAX_REPLY: usize = 64 << 20;

/// A thread that wants the user. `key` names the event, so phones announce it once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Alert {
    thread: String,
    kind: String,
    key: String,
}

#[derive(Deserialize)]
struct Status {
    alerts: Vec<Alert>,
}

type Request = (Bytes, oneshot::Sender<Bytes>);

#[derive(Default)]
struct Computer {
    /// The live connection and its number; a newer one from the same computer replaces it.
    link: Option<(u64, mpsc::Sender<Request>)>,
    lost: Option<Instant>,
    alerts: Vec<Alert>,
}

struct Relay {
    started: Instant,
    computers: Mutex<HashMap<String, Computer>>,
    /// Goes up whenever what phones are told may have changed.
    version: watch::Sender<u64>,
    push: Option<Arc<push::Pusher>>,
}

type Shared = Arc<Relay>;

/// The name in a subject such as `CN=woodhaven`.
fn device(headers: &HeaderMap) -> Result<String, StatusCode> {
    headers
        .get("x-client-subject")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("CN="))
        .filter(|n| valid(n))
        .map(str::to_owned)
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn valid(name: &str) -> bool {
    (1..=63).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Relay {
    fn new(push: Option<push::Pusher>) -> Shared {
        let version = watch::channel(0).0;
        let push = push.map(Arc::new);
        let relay = Arc::new(Self { started: Instant::now(), computers: Default::default(), version, push });
        relay.announce_after_grace();
        relay
    }

    fn announce(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    fn announce_after_grace(self: &Arc<Self>) {
        let relay = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(GRACE + Duration::from_millis(100)).await;
            relay.announce();
        });
    }

    /// A computer's alerts, or `Some(None)` when it's offline; nothing while it may just be
    /// reconnecting.
    fn look(&self, name: &str) -> Option<Option<Vec<Alert>>> {
        let computers = self.computers.lock().unwrap();
        let computer = computers.get(name);
        if let Some(c) = computer.filter(|c| c.link.is_some()) {
            return Some(Some(c.alerts.clone()));
        }
        let lost = computer.and_then(|c| c.lost).unwrap_or(self.started);
        (lost.elapsed() >= GRACE).then_some(None)
    }

    /// What phones are told about a computer.
    fn state(&self, name: &str) -> Option<Value> {
        Some(match self.look(name)? {
            Some(alerts) => json!({"computer":name,"online":true,"alerts":alerts}),
            None => json!({"computer":name,"online":false}),
        })
    }

    fn join(&self, name: &str) -> (u64, mpsc::Receiver<Request>) {
        let (tx, rx) = mpsc::channel(32);
        let mut computers = self.computers.lock().unwrap();
        let computer = computers.entry(name.to_owned()).or_default();
        let number = computer.link.as_ref().map_or(0, |l| l.0) + 1;
        computer.link = Some((number, tx));
        (number, rx)
    }

    fn leave(self: &Arc<Self>, name: &str, number: u64) {
        let mut computers = self.computers.lock().unwrap();
        let Some(computer) = computers.get_mut(name) else { return };
        if computer.link.as_ref().is_some_and(|l| l.0 == number) {
            computer.link = None;
            computer.lost = Some(Instant::now());
            self.announce_after_grace();
        }
    }

    fn set_alerts(&self, name: &str, number: u64, alerts: Vec<Alert>) {
        if let Some(c) = self.computers.lock().unwrap().get_mut(name)
            && c.link.as_ref().is_some_and(|l| l.0 == number)
        {
            c.alerts = alerts;
        }
        self.announce();
    }
}

/// A computer's connection. Frames to it are a request number (8 bytes) and the sealed request;
/// frames from it repeat the number, then a result byte and the sealed reply.
async fn connect(
    State(relay): State<Shared>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let name = device(&headers)?;
    Ok(ws.max_message_size(MAX_REPLY).max_frame_size(MAX_REPLY).on_upgrade(move |socket| async move {
        let (number, requests) = relay.join(&name);
        println!("{name} connected");
        let why = serve(&relay, &name, number, requests, socket).await;
        relay.leave(&name, number);
        println!("{name} disconnected: {why}");
    }))
}

async fn serve(
    relay: &Relay,
    name: &str,
    number: u64,
    mut requests: mpsc::Receiver<Request>,
    socket: WebSocket,
) -> &'static str {
    let (mut sink, mut stream) = socket.split();
    let mut waiting = HashMap::<u64, oneshot::Sender<Bytes>>::new();
    let (mut next, mut heard) = (0u64, Instant::now());
    let mut ping = tokio::time::interval(PING);
    // Tells the computer the name phones reach it by.
    let hello = Message::Text(json!({"name":name}).to_string().into());
    if sink.send(hello).await.is_err() {
        return "lost";
    }
    loop {
        let out = tokio::select! {
            request = requests.recv() => {
                let Some((body, reply)) = request else { return "replaced by a newer connection" };
                next += 1;
                waiting.insert(next, reply);
                Message::Binary([&next.to_be_bytes()[..], &body].concat().into())
            }
            _ = ping.tick() => {
                if heard.elapsed() > SILENCE {
                    return "silent";
                }
                waiting.retain(|_, reply| !reply.is_closed());
                Message::Ping(Bytes::new())
            }
            message = stream.next() => {
                let Some(Ok(message)) = message else { return "closed" };
                heard = Instant::now();
                match message {
                    Message::Binary(frame) if frame.len() > 8 => {
                        let id = u64::from_be_bytes(frame[..8].try_into().unwrap());
                        if let Some(reply) = waiting.remove(&id) {
                            let _ = reply.send(frame.slice(8..));
                        }
                    }
                    Message::Text(text) => match serde_json::from_str::<Status>(&text) {
                        Ok(status) => relay.set_alerts(name, number, status.alerts),
                        Err(_) => return "sent a status this relay can't read",
                    },
                    _ => {}
                }
                continue;
            }
        };
        if !matches!(timeout(Duration::from_secs(20), sink.send(out)).await, Ok(Ok(()))) {
            return "lost";
        }
    }
}

/// A phone's request for one computer.
async fn request(
    State(relay): State<Shared>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    device(&headers)?;
    let link = relay.computers.lock().unwrap().get(&name).and_then(|c| c.link.as_ref().map(|l| l.1.clone()));
    let (reply, answer) = oneshot::channel();
    link.ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .try_send((body, reply))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let frame = timeout(REPLY, answer)
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    match frame.first() {
        Some(0) => Ok(frame.slice(1..).into_response()),
        Some(1) => Err(StatusCode::UNAUTHORIZED),
        Some(2) => Err(StatusCode::FORBIDDEN),
        _ => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[derive(Deserialize)]
struct Watch {
    computers: String,
}

impl Watch {
    fn names(&self) -> Vec<String> {
        self.computers.split(',').filter(|n| valid(n)).take(32).map(str::to_owned).collect()
    }
}

/// How a phone's computers are now, for one that was woken by a push. Leaves out a computer that
/// may just be reconnecting.
async fn state(
    State(relay): State<Shared>,
    Query(watch): Query<Watch>,
    headers: HeaderMap,
) -> Result<Json<Vec<Value>>, StatusCode> {
    device(&headers)?;
    Ok(Json(watch.names().iter().filter_map(|n| relay.state(n)).collect()))
}

/// A phone's stream of what its computers want from the user: each one's state now, then again
/// whenever it changes.
async fn alerts(
    State(relay): State<Shared>,
    Query(watch): Query<Watch>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, StatusCode> {
    device(&headers)?;
    let names = watch.names();
    let version = relay.version.subscribe();
    let sent = vec![None; names.len()];
    let stream = futures_util::stream::unfold(
        (relay, names, version, sent),
        |(relay, names, mut version, mut sent)| async move {
            loop {
                version.borrow_and_update();
                let fresh = names.iter().zip(&mut sent).find_map(|(name, sent)| {
                    let state = relay.state(name)?.to_string();
                    (sent.as_ref() != Some(&state)).then(|| sent.insert(state).clone())
                });
                if let Some(state) = fresh {
                    return Some((Ok(Event::default().data(state)), (relay, names, version, sent)));
                }
                version.changed().await.ok()?;
            }
        },
    );
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(HEARTBEAT)))
}

fn app(relay: Shared) -> Router {
    Router::new()
        .route("/v1/connect", get(connect))
        .route("/v1/alerts", get(alerts))
        .route("/v1/state", get(state))
        .route("/v1/push", get(push::config).put(push::register))
        .route("/{computer}", post(request))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .with_state(relay)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let address = std::env::var("TJ_RELAY_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    // Messages are small and wanted at once, so none waits to be joined with the next.
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .expect("bind TJ_RELAY_LISTEN")
        .tap_io(|tcp| drop(tcp.set_nodelay(true)));
    let push = std::env::var_os("TJ_RELAY_PUSH").map(|dir| push::Pusher::open(dir.as_ref()).expect("TJ_RELAY_PUSH"));
    println!("listening on {address}{}", if push.is_some() { ", with push" } else { "" });
    let relay = Relay::new(push);
    tokio::spawn(push::run(relay.clone()));
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
    // Nothing is worth draining: computers and phones reconnect by themselves.
    tokio::select! {
        served = axum::serve(listener, app(relay)) => served.expect("serve"),
        _ = stop.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(subject: &str) -> HeaderMap {
        HeaderMap::from_iter([("x-client-subject".parse().unwrap(), subject.parse().unwrap())])
    }

    fn alert(key: &str) -> Alert {
        Alert { thread: "t".into(), kind: "approval".into(), key: key.into() }
    }

    #[test]
    fn names_come_only_from_a_plain_certificate_subject() {
        assert_eq!(device(&headers("CN=woodhaven")).unwrap(), "woodhaven");
        for bad in ["", "CN=", "woodhaven", "CN=a,O=b", "CN=a/b", "O=x,CN=woodhaven", "CN=Upper"] {
            assert!(device(&headers(bad)).is_err(), "{bad}");
        }
        assert!(device(&HeaderMap::new()).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_drop_is_not_reported() {
        let relay = Relay::new(None);
        assert_eq!(relay.state("a"), None, "unknown just after a restart");
        let (first, _rx) = relay.join("a");
        relay.set_alerts("a", first, vec![alert("1")]);
        let online = relay.state("a").unwrap().to_string();
        assert!(online.contains("approval"));
        relay.leave("a", first);
        assert_eq!(relay.state("a"), None);
        tokio::time::advance(GRACE).await;
        assert!(relay.state("a").unwrap().to_string().contains("false"));
        assert!(relay.state("never-seen").unwrap().to_string().contains("false"));
    }

    #[tokio::test]
    async fn a_replaced_connection_cannot_take_the_new_one_down() {
        let relay = Relay::new(None);
        let (old, mut old_requests) = relay.join("a");
        let (new, _rx) = relay.join("a");
        assert!(old_requests.recv().await.is_none(), "the old connection is told to stop");
        relay.set_alerts("a", new, vec![alert("new")]);
        relay.set_alerts("a", old, vec![]);
        relay.leave("a", old);
        assert!(relay.state("a").unwrap().to_string().contains("new"));
    }
}

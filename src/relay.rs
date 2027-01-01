//! TJ's connection to the relay that phones reach it through (see `relay/`). TJ dials out with
//! this computer's client certificate and holds one WebSocket, so it works from any network.
//!
//! The relay passes requests along without being able to read them: a phone and this computer
//! share a secret from the pairing QR code, and [`seal`] encrypts both directions with it.
use anyhow::{Context as _, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use ring::{aead, hmac, rand::SecureRandom};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::{
    Connector, connect_async_tls_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

/// Which side a sealed message comes from. Each has its own key.
#[derive(Clone, Copy)]
pub enum Side {
    Request,
    Reply,
}

pub const NONCE: usize = aead::NONCE_LEN;

fn key(secret: &str, side: Side) -> aead::LessSafeKey {
    let label: &[u8] = match side {
        Side::Request => b"tj1 request",
        Side::Reply => b"tj1 reply",
    };
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()), label);
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, tag.as_ref()).expect("32-byte key"))
}

/// AES-256-GCM under a key made from `secret`: a fresh nonce, then the ciphertext and tag.
/// `bound` isn't sent, but opening fails unless the other side has the same. A reply binds its
/// request's nonce, so the relay can't answer one request with another's reply.
pub fn seal(secret: &str, side: Side, bound: &[u8], text: &[u8]) -> Vec<u8> {
    let mut nonce = [0; NONCE];
    ring::rand::SystemRandom::new().fill(&mut nonce).expect("system randomness");
    let mut body = text.to_vec();
    key(secret, side)
        .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(bound), &mut body)
        .expect("message fits AES-GCM");
    [&nonce[..], &body].concat()
}

pub fn open(secret: &str, side: Side, bound: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, body) = sealed.split_at_checked(NONCE)?;
    let mut body = body.to_vec();
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
    let length = key(secret, side).open_in_place(nonce, aead::Aad::from(bound), &mut body).ok()?.len();
    body.truncate(length);
    Some(body)
}

/// `relay.toml`: the relay's address, and the PEM certificate and key that let this computer in.
#[derive(Clone, Serialize, Deserialize)]
pub struct Relay {
    address: String,
    certificate: String,
}

impl Relay {
    fn new(address: &str, certificate: String) -> Result<Self> {
        let address = address.trim().trim_start_matches("https://").trim_end_matches('/').to_ascii_lowercase();
        let (host, port) = address.split_once(':').unwrap_or((&address, "443"));
        ensure!(
            host.contains('.')
                && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
                && port.parse::<u16>().is_ok(),
            "Enter the relay's address, such as tj.example.com"
        );
        let relay = Self { address, certificate };
        relay.tls()?;
        Ok(relay)
    }

    fn tls(&self) -> Result<rustls::ClientConfig> {
        let pem = self.certificate.as_bytes();
        let chain = CertificateDer::pem_slice_iter(pem).collect::<Result<Vec<_>, _>>()?;
        ensure!(!chain.is_empty(), "The file has no certificate in it");
        let key =
            PrivateKeyDer::from_pem_slice(pem).context("The file needs the certificate's private key, unencrypted")?;
        let mut roots = rustls::RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .context("The key doesn't belong to the certificate")
    }
}

fn file() -> PathBuf {
    crate::store::Paths::from_env().config_dir.join("relay.toml")
}

fn load() -> Option<Relay> {
    toml::from_str(&fs::read_to_string(file()).ok()?).inspect_err(|e| eprintln!("relay.toml: {e}")).ok()
}

/// `tj relay ADDRESS CERTIFICATE.pem`, `tj relay off` or `tj relay`.
pub fn cli(args: &[String]) -> Result<()> {
    match args {
        [] => match load() {
            Some(relay) => println!("Relay {}", relay.address),
            None => println!("No relay. Set one with: tj relay ADDRESS CERTIFICATE.pem"),
        },
        [off] if off == "off" => {
            if file().exists() {
                fs::remove_file(file())?;
            }
            println!("Relay removed");
        }
        [address, certificate] => {
            let pem = fs::read_to_string(certificate).with_context(|| format!("Cannot read {certificate}"))?;
            let relay = Relay::new(address, pem)?;
            let path = file();
            let dir = path.parent().context("No config directory")?;
            fs::create_dir_all(dir)?;
            // It holds a private key, so it's never readable by others, even for a moment.
            let temp = dir.join(format!(".relay-{}", std::process::id()));
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?
                .write_all(toml::to_string(&relay)?.as_bytes())?;
            fs::rename(&temp, &path)?;
            println!("Relay {} saved", relay.address);
        }
        _ => bail!("Usage: tj relay ADDRESS CERTIFICATE.pem, or tj relay off"),
    }
    crate::remote::tell_host("relay");
    Ok(())
}

#[derive(Clone)]
enum State {
    Off,
    Trying(String),
    /// Phones reach this computer at this address.
    Connected(String),
}
static STATE: Mutex<State> = Mutex::new(State::Off);

fn set_state(state: State) {
    *STATE.lock().unwrap() = state;
}

/// The address phones use, such as `tj.example.com/laptop`, while the relay is connected.
pub fn address() -> Option<String> {
    match &*STATE.lock().unwrap() {
        State::Connected(address) => Some(address.clone()),
        _ => None,
    }
}

/// The connection in a sentence, for Settings and `tj pair`.
pub fn status() -> String {
    match &*STATE.lock().unwrap() {
        State::Off => "No relay yet. Set it once in a terminal: tj relay ADDRESS CERTIFICATE.pem".into(),
        State::Trying(why) => why.clone(),
        State::Connected(address) => format!("Connected as {address}"),
    }
}

/// What to tell the user about a failed connection.
fn explain(error: &str) -> String {
    let refused = ["CertificateUnknown", "BadCertificate", "AccessDenied", "CertificateRevoked", "UnknownCA"];
    if refused.iter().any(|r| error.contains(r)) {
        "The relay refused this computer's certificate.".into()
    } else if error.contains("CertificateExpired") {
        "This computer's certificate has expired.".into()
    } else if error.contains("401") {
        "The relay's proxy doesn't pass on certificate names.".into()
    } else {
        format!("Can't reach the relay: {error}")
    }
}

/// Keeps the connection up until the process ends. `reload` changes when `relay.toml` does;
/// `alerts` holds the latest status for phones.
pub async fn run(mut reload: watch::Receiver<u64>, alerts: watch::Receiver<String>, requests: crate::remote::Sender) {
    loop {
        reload.borrow_and_update();
        let Some(relay) = load() else {
            set_state(State::Off);
            if reload.changed().await.is_err() {
                return;
            }
            continue;
        };
        set_state(State::Trying("Connecting to the relay…".into()));
        let mut wait = 1;
        loop {
            let began = Instant::now();
            let ended = tokio::select! {
                ended = connection(&relay, alerts.clone(), requests.clone()) => ended,
                _ = reload.changed() => break,
            };
            let why = ended.err().map_or("The relay closed the connection".into(), |e| e.to_string());
            set_state(State::Trying(explain(&why)));
            wait = if began.elapsed() > Duration::from_secs(60) { 1 } else { (wait * 2).min(30) };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
                _ = reload.changed() => break,
            }
        }
    }
}

async fn connection(relay: &Relay, mut alerts: watch::Receiver<String>, requests: crate::remote::Sender) -> Result<()> {
    let limits = WebSocketConfig::default().max_message_size(Some(32 << 20)).max_frame_size(Some(32 << 20));
    let tls = Connector::Rustls(Arc::new(relay.tls()?));
    let url = format!("wss://{}/v1/connect", relay.address);
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(20),
        connect_async_tls_with_config(url, Some(limits), false, Some(tls)),
    )
    .await
    .context("no answer")??;
    let (mut sink, mut stream) = socket.split();
    let (replies, mut ready) = mpsc::unbounded_channel::<Vec<u8>>();
    alerts.mark_changed();
    // The relay pings every 30 seconds. After a suspend the connection is dead, but the
    // monotonic clock didn't run, so the wall clock is checked as well.
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    let (mut heard, mut wall) = (Instant::now(), SystemTime::now());
    loop {
        let out = tokio::select! {
            message = stream.next() => {
                let message = message.context("closed")??;
                heard = Instant::now();
                match message {
                    Message::Text(hello) => {
                        let hello: serde_json::Value = serde_json::from_str(&hello)?;
                        let name = hello["name"].as_str().context("unexpected greeting")?;
                        set_state(State::Connected(format!("{}/{name}", relay.address)));
                    }
                    Message::Binary(frame) if frame.len() > 8 => {
                        let (requests, replies) = (requests.clone(), replies.clone());
                        tokio::spawn(async move {
                            let reply = crate::remote::answer(&frame[8..], &requests).await;
                            let _ = replies.send([&frame[..8], &reply].concat());
                        });
                    }
                    Message::Close(_) => bail!("closed"),
                    _ => {}
                }
                continue;
            }
            reply = ready.recv() => Message::Binary(reply.context("closed")?.into()),
            changed = alerts.changed() => {
                changed?;
                Message::Text(alerts.borrow_and_update().clone().into())
            }
            _ = tick.tick() => {
                let asleep = wall.elapsed().is_ok_and(|gap| gap > Duration::from_secs(45));
                wall = SystemTime::now();
                ensure!(!asleep, "reconnecting after sleep");
                ensure!(heard.elapsed() < Duration::from_secs(75), "the connection went silent");
                continue;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), sink.send(out)).await.context("the connection stalled")??;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_messages_open_only_with_the_same_secret_side_and_binding() {
        let sealed = seal("secret", Side::Request, b"phone", b"hello");
        assert_eq!(open("secret", Side::Request, b"phone", &sealed).unwrap(), b"hello");
        assert!(open("other", Side::Request, b"phone", &sealed).is_none());
        assert!(open("secret", Side::Reply, b"phone", &sealed).is_none());
        assert!(open("secret", Side::Request, b"tablet", &sealed).is_none());
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(open("secret", Side::Request, b"phone", &changed).is_none());
        assert!(open("secret", Side::Request, b"phone", &sealed[..5]).is_none());
        assert_ne!(sealed, seal("secret", Side::Request, b"phone", b"hello"), "nonces are fresh");
    }

    #[test]
    fn opens_what_the_phone_apps_seal() {
        // The same fixed message is checked by the Android tests (SealTest.kt).
        let sealed = [&[7u8; NONCE][..], &fixed(b"{\"op\":\"snapshot\"}")].concat();
        assert_eq!(open("0123456789abcdef", Side::Request, &[1; 16], &sealed).unwrap(), b"{\"op\":\"snapshot\"}");
        let hex: String = sealed[NONCE..].iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, include_str!("../tests/fixtures/sealed-request.hex").trim());
    }

    fn fixed(text: &[u8]) -> Vec<u8> {
        let mut body = text.to_vec();
        key("0123456789abcdef", Side::Request)
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key([7; NONCE]),
                aead::Aad::from([1; 16]),
                &mut body,
            )
            .unwrap();
        body
    }

    #[test]
    fn bad_addresses_and_certificates_are_refused() {
        for bad in ["", "laptop", "a.b/c", "user@a.b", "a.b:x"] {
            assert!(Relay::new(bad, String::new()).is_err_and(|e| e.to_string().contains("address")), "{bad}");
        }
        assert!(Relay::new("tj.example.com", "nothing".into()).is_err_and(|e| e.to_string().contains("certificate")));
    }

    #[test]
    fn failures_name_the_cause() {
        assert!(explain("received fatal alert: CertificateUnknown").contains("refused"));
        assert!(explain("dns error").contains("dns error"));
    }
}

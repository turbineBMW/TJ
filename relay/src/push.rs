//! Wakes phones through Google's push service (Firebase Cloud Messaging), for an owner who set
//! it up. A push is empty: it only makes the phone ask this relay what is new.
//!
//! The folder in `TJ_RELAY_PUSH` holds the two files from Firebase. `phones.json` there is the
//! only thing the relay writes: which phone wants to hear about which computers and threads.
use crate::{Alert, Shared, device, valid};
use aws_lc_rs::{rand::SystemRandom, rsa::KeyPair, signature::RSA_PKCS1_SHA256};
use axum::{Json, extract::State, http::HeaderMap, http::StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

const PACKAGE: &str = "dev.turbinebmw.tj";
/// More than any owner has; a phone that reinstalls the app leaves its old entry until Google
/// says it's gone.
const PHONES: usize = 32;

/// What a phone follows on each computer: some threads, or with `None` all of them.
type Computers = BTreeMap<String, Option<HashSet<String>>>;

#[derive(Clone, Serialize, Deserialize)]
struct Phone {
    /// Google's address for the app on that phone.
    token: String,
    computers: Computers,
    /// The state of each computer the phone was last woken for.
    #[serde(skip)]
    told: HashMap<String, Told>,
}

/// The alerts (thread and key) of a computer, or `None` while it's offline.
type Told = Option<HashSet<(String, String)>>;

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum Push {
    /// Something was dealt with, so its notification can go. That may wait until the phone wakes.
    Clear,
    News,
}

impl Phone {
    /// Whether to wake the phone, given each computer's state. Remembers them as told.
    fn push(&mut self, state: impl Fn(&str) -> Option<Option<Vec<Alert>>>) -> Option<Push> {
        let mut push = None;
        for (name, threads) in &self.computers {
            let Some(state) = state(name) else { continue };
            let now: Told = state.map(|alerts| {
                // No thread stands for a prompt that may hold up any of them.
                let wanted = |t: &String| t.is_empty() || threads.as_ref().is_none_or(|all| all.contains(t));
                alerts.into_iter().filter(|a| wanted(&a.thread)).map(|a| (a.thread, a.key)).collect()
            });
            let why = match (self.told.get(name), &now) {
                // After a restart. The phone may have missed these; it knows which it has shown.
                (None, now) => now.as_ref().is_some_and(|n| !n.is_empty()).then_some(Push::News),
                (Some(Some(old)), Some(new)) if new.is_subset(old) => (new != old).then_some(Push::Clear),
                (Some(None), None) => None,
                _ => Some(Push::News),
            };
            self.told.insert(name.clone(), now);
            if why > push {
                push = why;
            }
        }
        push
    }
}

#[derive(Deserialize)]
struct Account {
    client_email: String,
    private_key: String,
    token_uri: String,
}

pub struct Pusher {
    file: PathBuf,
    /// What the app needs to know about the Firebase project. None of it is secret.
    client: Value,
    account: Account,
    key: KeyPair,
    send_url: String,
    http: ureq::Agent,
    access: Mutex<Option<(String, Instant)>>,
    phones: Mutex<Vec<Phone>>,
}

enum Sent {
    Yes,
    /// The app is gone from that phone, or has a new token.
    Gone,
    Later(String),
    No(String),
}

impl Pusher {
    /// Reads `dir`. Fails when its files aren't usable, which the owner should hear at once.
    pub fn open(dir: &Path) -> Result<Self, String> {
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).map_err(|e| format!("{name}: {e}"));
        let account: Account = serde_json::from_str(&read("service-account.json")?)
            .map_err(|e| format!("service-account.json isn't a service account key: {e}"))?;
        let google: Value =
            serde_json::from_str(&read("google-services.json")?).map_err(|e| format!("google-services.json: {e}"))?;
        let client = client(&google).ok_or(format!("google-services.json has no Android app {PACKAGE}"))?;
        let key = key(&account.private_key).ok_or("service-account.json has no usable private key")?;
        let file = dir.join("phones.json");
        let phones = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text).map_err(|e| format!("phones.json: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("phones.json: {e}")),
        };
        let google = std::env::var("TJ_RELAY_FCM").unwrap_or_else(|_| "https://fcm.googleapis.com".into());
        let send_url = format!("{google}/v1/projects/{}/messages:send", client["project_id"].as_str().unwrap());
        let http = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build()
            .into();
        let pusher =
            Self { file, client, account, key, send_url, http, access: Mutex::new(None), phones: Mutex::new(phones) };
        // Better to find out now than when a phone registers.
        pusher.save(&pusher.phones.lock().unwrap()).map_err(|e| format!("phones.json: {e}"))?;
        Ok(pusher)
    }

    fn save(&self, phones: &[Phone]) -> std::io::Result<()> {
        let new = self.file.with_extension("new");
        std::fs::write(&new, serde_json::to_vec(phones)?)?;
        std::fs::rename(new, &self.file)
    }

    /// An access token from Google, which lasts an hour.
    fn access(&self) -> Result<String, Sent> {
        let mut access = self.access.lock().unwrap();
        if let Some((token, until)) = &*access
            && *until > Instant::now()
        {
            return Ok(token.clone());
        }
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let claims = json!({"iss":self.account.client_email,"scope":"https://www.googleapis.com/auth/firebase.messaging",
            "aud":self.account.token_uri,"iat":now,"exp":now + 3600});
        let form = [
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", &jwt(&self.key, &claims).ok_or(Sent::No("can't sign".into()))?),
        ];
        let mut reply =
            self.http.post(&self.account.token_uri).send_form(form).map_err(|e| Sent::Later(e.to_string()))?;
        let status = reply.status().as_u16();
        let body: Value = reply.body_mut().read_json().unwrap_or_default();
        let Some(token) = body["access_token"].as_str() else {
            let why = format!("no access from Google: HTTP {status} {}", body["error_description"]);
            return Err(if status == 429 || status >= 500 { Sent::Later(why) } else { Sent::No(why) });
        };
        let lasts = body["expires_in"].as_u64().unwrap_or(3600).saturating_sub(300);
        *access = Some((token.into(), Instant::now() + Duration::from_secs(lasts)));
        Ok(token.into())
    }

    fn send(&self, token: &str, push: Push) -> Sent {
        let access = match self.access() {
            Ok(access) => access,
            Err(why) => return why,
        };
        let android = match push {
            // Not collapsible: Google slows those down after the first twenty.
            Push::News => json!({"priority":"high","ttl":"86400s"}),
            Push::Clear => json!({"priority":"normal","ttl":"86400s","collapse_key":"clear"}),
        };
        let news = if push == Push::News { "1" } else { "0" };
        let message = json!({"message":{"token":token,"data":{"news":news},"android":android}});
        let reply =
            self.http.post(&self.send_url).header("Authorization", format!("Bearer {access}")).send_json(message);
        let mut reply = match reply {
            Ok(reply) => reply,
            Err(e) => return Sent::Later(e.to_string()),
        };
        let status = reply.status().as_u16();
        if status == 200 {
            return Sent::Yes;
        }
        let body: Value = reply.body_mut().read_json().unwrap_or_default();
        let why = format!("HTTP {status} {}", body["error"]["message"]);
        let gone = body["error"]["details"].as_array().is_some_and(|d| {
            d.iter().any(|d| d["errorCode"] == "UNREGISTERED" || d["errorCode"] == "SENDER_ID_MISMATCH")
        });
        match status {
            _ if gone => Sent::Gone,
            401 => {
                *self.access.lock().unwrap() = None;
                Sent::Later(why)
            }
            429 | 500.. => Sent::Later(why),
            _ => Sent::No(why),
        }
    }

    /// Sends one push, trying again for a while when Google can't be reached.
    async fn deliver(self: Arc<Self>, token: String, push: Push) {
        for wait in [2, 10, 60, 0] {
            let (pusher, to) = (self.clone(), token.clone());
            let sent = tokio::task::spawn_blocking(move || pusher.send(&to, push)).await;
            match sent {
                Ok(Sent::Yes) => return,
                Ok(Sent::Gone) => {
                    let mut phones = self.phones.lock().unwrap();
                    phones.retain(|p| p.token != token);
                    let _ = self.save(&phones);
                    return println!("a phone is no longer registered for push");
                }
                Ok(Sent::Later(why)) if wait > 0 => println!("push failed, trying again: {why}"),
                Ok(Sent::Later(why) | Sent::No(why)) => return println!("push failed: {why}"),
                Err(why) => return println!("push failed: {why}"),
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    }
}

/// What the app needs of `google-services.json`.
fn client(google: &Value) -> Option<Value> {
    let app = google["client"]
        .as_array()?
        .iter()
        .find(|c| c["client_info"]["android_client_info"]["package_name"] == PACKAGE)?;
    Some(json!({
        "project_id": google["project_info"]["project_id"].as_str()?,
        "sender_id": google["project_info"]["project_number"].as_str()?,
        "app_id": app["client_info"]["mobilesdk_app_id"].as_str()?,
        "api_key": app["api_key"][0]["current_key"].as_str()?,
    }))
}

fn key(pem: &str) -> Option<KeyPair> {
    let base64: String = pem.lines().filter(|l| !l.starts_with("-----")).map(str::trim).collect();
    KeyPair::from_pkcs8(&base64::engine::general_purpose::STANDARD.decode(base64).ok()?).ok()
}

fn jwt(key: &KeyPair, claims: &Value) -> Option<String> {
    let part = |v: &Value| URL_SAFE_NO_PAD.encode(v.to_string());
    let text = format!("{}.{}", part(&json!({"alg":"RS256","typ":"JWT"})), part(claims));
    let mut signature = vec![0; key.public_modulus_len()];
    key.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), text.as_bytes(), &mut signature).ok()?;
    Some(format!("{text}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// Wakes phones whenever what they follow changes, for as long as the relay runs.
pub async fn run(relay: Shared) {
    let Some(pusher) = relay.push.clone() else { return };
    let mut version = relay.version.subscribe();
    loop {
        version.borrow_and_update();
        for phone in pusher.phones.lock().unwrap().iter_mut() {
            if let Some(push) = phone.push(|name| relay.look(name)) {
                tokio::spawn(pusher.clone().deliver(phone.token.clone(), push));
            }
        }
        if version.changed().await.is_err() {
            return;
        }
    }
}

/// The Firebase project the app registers with. 404 tells it to hold a connection instead.
pub async fn config(State(relay): State<Shared>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    device(&headers)?;
    relay.push.as_ref().map(|p| Json(p.client.clone())).ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
pub struct Registration {
    token: String,
    computers: Computers,
}

/// Replaces what a phone wants to be woken for; without computers it's forgotten.
pub async fn register(
    State(relay): State<Shared>,
    headers: HeaderMap,
    Json(wish): Json<Registration>,
) -> Result<StatusCode, StatusCode> {
    device(&headers)?;
    let pusher = relay.push.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let threads = wish.computers.values().flatten().flatten();
    let fits = (1..=4096).contains(&wish.token.len())
        && wish.computers.len() <= 32
        && wish.computers.keys().all(|n| valid(n))
        && threads.clone().count() <= 1000
        && threads.clone().all(|t| t.len() <= 128);
    if !fits {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut phones = pusher.phones.lock().unwrap();
    let old = phones.iter().position(|p| p.token == wish.token);
    if old.is_some_and(|i| phones[i].computers == wish.computers) {
        return Ok(StatusCode::NO_CONTENT);
    }
    let told = old.map(|i| phones.remove(i).told).unwrap_or_default();
    if !wish.computers.is_empty() {
        let mut phone = Phone { token: wish.token, computers: wish.computers, told };
        // The phone is in use and can see for itself how things are now.
        phone.push(|name| relay.look(name));
        phones.push(phone);
        if phones.len() > PHONES {
            phones.remove(0);
        }
    }
    pusher.save(&phones).map_err(|e| {
        println!("can't save phones.json: {e}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{
        encoding::{AsDer, Pkcs8V1Der},
        rsa::KeySize,
        signature::{KeyPair as _, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey},
    };

    fn alert(thread: &str, key: &str) -> Alert {
        Alert { thread: thread.into(), kind: "approval".into(), key: key.into() }
    }

    fn phone(threads: Option<&[&str]>) -> Phone {
        let threads = threads.map(|t| t.iter().map(|t| t.to_string()).collect());
        Phone { token: "t".into(), computers: [("a".into(), threads)].into(), told: HashMap::new() }
    }

    #[test]
    fn wakes_a_phone_once_for_each_change() {
        let mut p = phone(None);
        assert_eq!(p.push(|_| Some(Some(vec![]))), None);
        assert_eq!(p.push(|_| Some(Some(vec![alert("x", "1")]))), Some(Push::News));
        assert_eq!(p.push(|_| Some(Some(vec![alert("x", "1")]))), None);
        assert_eq!(p.push(|_| None), None, "may just be reconnecting");
        assert_eq!(p.push(|_| Some(Some(vec![alert("x", "2")]))), Some(Push::News));
        assert_eq!(p.push(|_| Some(Some(vec![]))), Some(Push::Clear));
        assert_eq!(p.push(|_| Some(None)), Some(Push::News), "went offline");
        assert_eq!(p.push(|_| Some(None)), None);
        assert_eq!(p.push(|_| Some(Some(vec![]))), Some(Push::News), "is back");
    }

    #[test]
    fn only_threads_with_a_bell_wake_it() {
        let mut p = phone(Some(&["x"]));
        assert_eq!(p.push(|_| Some(Some(vec![alert("y", "1")]))), None);
        assert_eq!(p.push(|_| Some(Some(vec![alert("x", "1"), alert("y", "1")]))), Some(Push::News));
        assert_eq!(p.push(|_| Some(Some(vec![alert("x", "1")]))), None);
        assert_eq!(
            p.push(|_| Some(Some(vec![alert("x", "1"), alert("", "p")]))),
            Some(Push::News),
            "any thread's prompt"
        );
    }

    #[test]
    fn after_a_restart_only_open_alerts_wake_it() {
        let stored = serde_json::to_string(&phone(None)).unwrap();
        let fresh = || serde_json::from_str::<Phone>(&stored).unwrap();
        assert_eq!(fresh().push(|_| Some(None)), None);
        assert_eq!(fresh().push(|_| Some(Some(vec![alert("x", "1")]))), Some(Push::News));
    }

    #[test]
    fn signs_what_google_can_check() {
        let made = KeyPair::generate(KeySize::Rsa2048).unwrap();
        let der: Pkcs8V1Der = made.as_der().unwrap();
        let body = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\n");
        let token = jwt(&key(&pem).unwrap(), &json!({"iss":"me"})).unwrap();
        let (text, signature) = token.rsplit_once('.').unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, made.public_key().as_ref())
            .verify(text.as_bytes(), &URL_SAFE_NO_PAD.decode(signature).unwrap())
            .unwrap();
    }

    #[test]
    fn finds_this_app_among_the_projects_apps() {
        let app = |package: &str, id: &str| json!({"client_info":{"mobilesdk_app_id":id,"android_client_info":{"package_name":package}},"api_key":[{"current_key":"k"}]});
        let google = json!({"project_info":{"project_id":"p","project_number":"7"},"client":[app("other", "1"), app(PACKAGE, "2")]});
        assert_eq!(client(&google).unwrap(), json!({"project_id":"p","sender_id":"7","app_id":"2","api_key":"k"}));
        assert!(client(&json!({"client":[]})).is_none());
    }
}

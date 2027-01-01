//! What makes a phone's refresh small: parts it already has are left out, lists it mostly has are
//! sent as changes, and replies can be compressed before they are sealed.
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
};

/// A short digest of part of a reply. The phone sends back the tags it holds and gets only the
/// parts that changed, so an idle thread costs a few hundred bytes instead of up to 100 KB.
pub fn tag(value: &Value) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(value.to_string());
    digest[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// Goes up with each snapshot of this process, so a phone can tell an older reply that arrives
/// late from a newer one.
fn sequence() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// Parts sent lately, by tag, to work out changes against. A phone names the tag it has.
#[derive(Default)]
pub struct Sent(VecDeque<(String, Value)>);

impl Sent {
    /// Enough for the project list and open thread of a few phones and a few refreshes.
    const KEPT: usize = 12;

    fn get(&self, tag: &Value) -> Option<&Value> {
        self.0.iter().find(|(t, _)| tag == t.as_str()).map(|(_, v)| v)
    }
    fn keep(&mut self, tag: &str, value: Value) {
        self.0.retain(|(t, _)| t != tag);
        self.0.push_front((tag.to_owned(), value));
        self.0.truncate(Self::KEPT);
    }
}

/// `new` with each item that `old` has too given as its place there. An item is never a number
/// itself, so the two can't be confused.
fn changes(old: &Value, new: &Value) -> Value {
    let (Some(old), Some(new)) = (old.as_array(), new.as_array()) else { return new.clone() };
    let place = |(i, item): (usize, &Value)| {
        if old.get(i) == Some(item) { Some(i) } else { old.iter().position(|o| o == item) }
    };
    new.iter().enumerate().map(|(i, item)| place((i, item)).map_or_else(|| item.clone(), |p| json!(p))).collect()
}

/// Builds the snapshot reply. A phone that sends no tags gets every part, and one that doesn't
/// ask for changes gets whole parts.
pub fn snapshot(sent: &mut Sent, projects: Value, detail: Value, askpass: Value, b: &Value) -> Value {
    let (projects_tag, detail_tag, askpass_tag) = (tag(&projects), tag(&detail), tag(&askpass));
    let mut reply = json!({"seq":sequence(),"tag":projects_tag,"detail_tag":detail_tag,"askpass_tag":askpass_tag});
    let delta = b["delta"] == true;
    if b["have"] == projects_tag {
        reply["same"] = json!(true);
    } else {
        match sent.get(&b["have"]).filter(|_| delta) {
            Some(old) => reply["projects_delta"] = changes(old, &projects),
            None => reply["projects"] = projects.clone(),
        }
        sent.keep(&projects_tag, projects);
    }
    if b["have_detail"] == detail_tag {
        reply["detail_same"] = json!(true);
    } else {
        match sent.get(&b["have_detail"]).filter(|old| delta && detail.is_object() && old.is_object()) {
            Some(old) => {
                let mut short = detail.clone();
                short["rows"] = changes(&old["rows"], &detail["rows"]);
                // The catalog is large and hardly ever changes.
                if old["models"] == detail["models"] {
                    short.as_object_mut().unwrap().remove("models");
                }
                reply["detail_delta"] = short;
            }
            None => reply["detail"] = detail.clone(),
        }
        if detail.is_object() {
            sent.keep(&detail_tag, detail);
        }
    }
    if b["have_askpass"] == askpass_tag {
        reply["askpass_same"] = json!(true);
    } else {
        reply["askpass"] = askpass;
    }
    reply
}

/// Whether a reply tells the phone that sent `b` anything new. Without news, a phone that said it
/// can wait isn't answered yet.
pub fn news(b: &Value, reply: &Value) -> bool {
    match b["op"].as_str() {
        Some("terminal") => b["have"] != reply["tag"],
        _ => ["same", "detail_same", "askpass_same"].iter().any(|part| reply[part] != true),
    }
}

/// Below this, compressing saves nothing worth the work.
const SMALL: usize = 1024;

/// The bytes to seal for a reply. A phone that asks for it with `z` gets a large one as a 1 and
/// then zlib data; anything else is plain JSON, which never starts with a 1.
///
/// Only replies are compressed. A request can hold a password, and its size would then say
/// something about it.
pub fn pack(reply: &Value, compress: bool) -> Vec<u8> {
    let text = reply.to_string().into_bytes();
    if !compress || text.len() < SMALL {
        return text;
    }
    [&[1], &miniz_oxide::deflate::compress_to_vec_zlib(&text, 6)[..]].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a phone does with a list of changes.
    fn rebuilt(old: &Value, new: &Value) -> Value {
        new.as_array().unwrap().iter().map(|v| v.as_u64().map_or(v.clone(), |i| old[i as usize].clone())).collect()
    }

    #[test]
    fn a_phone_gets_only_parts_it_does_not_have() {
        let mut sent = Sent::default();
        let projects = json!([{"id":"p","threads":[]}]);
        let detail = json!({"rows":[{"role":"You","text":"hi"}],"models":[]});
        let (asks, more) = (json!([]), json!([{"id":"a"}]));
        let b = json!({"op":"snapshot"});
        let full = snapshot(&mut sent, projects.clone(), detail.clone(), asks.clone(), &b);
        assert_eq!((&full["projects"], &full["detail"], &full["askpass"]), (&projects, &detail, &asks));
        assert!(news(&b, &full));

        let have = json!({"op":"snapshot","have":full["tag"],"have_detail":full["detail_tag"],"have_askpass":full["askpass_tag"]});
        let short = snapshot(&mut sent, projects.clone(), detail.clone(), asks.clone(), &have);
        for (part, same) in [("projects", "same"), ("detail", "detail_same"), ("askpass", "askpass_same")] {
            assert!(short.get(part).is_none() && short[same] == true, "{part}");
        }
        assert!(!news(&have, &short));
        assert!(short["seq"].as_u64() > full["seq"].as_u64());

        // Phones from before changes get the whole part.
        let changed = snapshot(&mut sent, projects.clone(), json!({"rows":[],"models":[]}), asks, &have);
        assert_eq!((&changed["same"], &changed["detail"]["rows"]), (&json!(true), &json!([])));
        assert!(news(&have, &changed));
        // A prompt alone is news.
        assert!(news(&have, &snapshot(&mut sent, projects, detail, more, &have)));
    }

    #[test]
    fn changes_rebuild_the_whole() {
        let mut sent = Sent::default();
        let row = |text: &str| json!({"role":"Agent","text":text});
        let old = json!({"rows":[row("a"),row("b"),row("c")],"models":[{"value":"m"}],"cost":1});
        let new = json!({"rows":[row("b"),row("c, longer"),row("d")],"models":[{"value":"m"}],"cost":2});
        let (before, after) = (json!([{"id":"p"},{"id":"q"}]), json!([{"id":"p","busy":true},{"id":"q"}]));
        let first = snapshot(&mut sent, before.clone(), old.clone(), json!([]), &json!({}));
        let have = json!({"delta":true,"have":first["tag"],"have_detail":first["detail_tag"]});
        let reply = snapshot(&mut sent, after.clone(), new.clone(), json!([]), &have);
        assert_eq!(reply["projects_delta"], json!([{"id":"p","busy":true},1]));
        assert_eq!(rebuilt(&before, &reply["projects_delta"]), after);
        let short = &reply["detail_delta"];
        assert_eq!(short["rows"], json!([1, row("c, longer"), row("d")]));
        assert_eq!(rebuilt(&old["rows"], &short["rows"]), new["rows"]);
        assert!(short.get("models").is_none() && short["cost"] == 2);
        // A tag this process never sent, as after a restart, gets everything.
        let unknown = json!({"delta":true,"have":"x","have_detail":"y"});
        let full = snapshot(&mut sent, after.clone(), new.clone(), json!([]), &unknown);
        assert_eq!((&full["projects"], &full["detail"]), (&after, &new));
    }

    #[test]
    fn only_large_replies_are_compressed_and_only_when_asked() {
        let (small, large) = (json!({"a":1}), json!({"text":"word ".repeat(1000)}));
        assert_eq!(pack(&small, true), small.to_string().into_bytes());
        assert_eq!(pack(&large, false), large.to_string().into_bytes());
        let packed = pack(&large, true);
        assert!(packed[0] == 1 && packed.len() < 500, "{}", packed.len());
        let text = miniz_oxide::inflate::decompress_to_vec_zlib(&packed[1..]).unwrap();
        assert_eq!(text, large.to_string().into_bytes());
    }
}

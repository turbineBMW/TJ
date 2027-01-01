//! Password prompts from the askpass shell plugin (`turbinebmw.askpass`), so a phone can answer
//! them: sudo, pkexec, SSH and Vord. The plugin offers them on a socket in its private runtime
//! directory; the dialog on the computer stays up and either one can answer.
//!
//! An answer may hold a password. It's only passed on: never stored, logged or put in an error.
use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};

/// Set for every agent TJ starts, to the thread it works in.
pub const THREAD_ENV: &str = "TJ_THREAD";

fn socket() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("turbinebmw-askpass/answers.sock"))
}

/// Calls `changed` with the open prompts, oldest first, whenever they change, until it returns
/// false. Waits for the plugin when it isn't running.
pub fn watch(changed: impl Fn(Vec<Value>) -> bool + Send + 'static) {
    let Some(path) = socket() else { return };
    std::thread::spawn(move || {
        loop {
            if let Ok(stream) = UnixStream::connect(&path) {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    if let Some(prompts) = prompts(&line, thread_of)
                        && !changed(prompts)
                    {
                        return;
                    }
                }
                if !changed(Vec::new()) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_secs(15));
        }
    });
}

/// The prompts in a line from the plugin, each with the `thread` that caused it, if one did.
fn prompts(line: &str, thread_of: impl Fn(u64) -> Option<String>) -> Option<Vec<Value>> {
    let mut message: Value = serde_json::from_str(line).ok()?;
    let Value::Array(mut list) = message["requests"].take() else { return None };
    list.retain(|p| p["id"].is_string());
    for prompt in &mut list {
        let pid = prompt["pid"].as_u64().unwrap_or(0);
        prompt["thread"] = json!(thread_of(pid).unwrap_or_default());
        prompt.as_object_mut()?.remove("pid");
    }
    Some(list)
}

/// The thread whose agent is `pid` or started it. sudo's own environment can't be read, but the
/// shell above it has the same.
fn thread_of(mut pid: u64) -> Option<String> {
    for _ in 0..64 {
        if pid <= 1 {
            return None;
        }
        if let Some(thread) = fs::read(format!("/proc/{pid}/environ")).ok().and_then(|env| variable(&env)) {
            return Some(thread);
        }
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        pid = status.lines().find_map(|l| l.strip_prefix("PPid:"))?.trim().parse().ok()?;
    }
    None
}

fn variable(environ: &[u8]) -> Option<String> {
    let value = environ
        .split(|b| *b == 0)
        .find_map(|v| v.strip_prefix(THREAD_ENV.as_bytes())?.strip_prefix(b"=").filter(|v| !v.is_empty()))?;
    String::from_utf8(value.to_vec()).ok()
}

/// Passes a phone's answer on. Fails when that prompt is no longer open. Blocks for a moment.
pub fn answer(body: &Value) -> Result<()> {
    let path = socket().context("No askpass plugin on this computer")?;
    answer_on(UnixStream::connect(path).context("The password dialog isn't running")?, body)
}

fn answer_on(mut stream: UnixStream, body: &Value) -> Result<()> {
    let message = json!({
        "id": body["prompt"].as_str().context("Missing prompt")?,
        "ok": body["ok"].as_bool().context("Missing answer")?,
        "value": body["value"].as_str().unwrap_or_default(),
        "keep": body["keep"].as_str().unwrap_or_default(),
    });
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(format!("{message}\n").as_bytes())?;
    for line in BufReader::new(stream).lines() {
        let line = line.context("The password dialog didn't reply")?;
        let reply: Value = serde_json::from_str(&line).unwrap_or_default();
        if let Some(answered) = reply["answered"].as_bool() {
            ensure!(answered, "That prompt is gone. It was answered on the computer, or it timed out.");
            return Ok(());
        }
    }
    anyhow::bail!("The password dialog closed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_name_their_thread_instead_of_a_process() {
        let line = r#"{"requests":[{"id":"a","pid":7,"title":"sudo password"},{"id":"b","pid":8},{"pid":7}]}"#;
        let list = prompts(line, |pid| (pid == 7).then(|| "t1".to_owned())).unwrap();
        assert_eq!(list, [json!({"id":"a","title":"sudo password","thread":"t1"}), json!({"id":"b","thread":""})]);
        assert!(prompts(r#"{"answered":true}"#, |_| None).is_none());
        assert!(prompts("nonsense", |_| None).is_none());
    }

    #[test]
    fn a_thread_is_found_through_its_processes() {
        assert_eq!(variable(b"HOME=/x\0TJ_THREAD=t1\0A=b\0").as_deref(), Some("t1"));
        assert!(variable(b"TJ_THREADS=t1\0TJ_THREAD=\0").is_none());
        // The inner process hides the variable; its parent still has it.
        let mut shell = std::process::Command::new("sh")
            .args(["-c", "env -u TJ_THREAD sleep 5 & echo $!; wait"])
            .env(THREAD_ENV, "t2")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(shell.stdout.take().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(thread_of(line.trim().parse().unwrap()).as_deref(), Some("t2"));
        let _ = std::process::Command::new("kill").arg(line.trim()).status();
        shell.wait().unwrap();
    }

    #[test]
    fn answers_say_when_the_prompt_is_gone() {
        for (reply, works) in [(true, true), (false, false)] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let plugin = std::thread::spawn(move || {
                let mut lines = BufReader::new(theirs.try_clone().unwrap());
                let mut line = String::new();
                lines.read_line(&mut line).unwrap();
                (&theirs).write_all(format!("{{\"requests\":[]}}\n{{\"answered\":{reply}}}\n").as_bytes()).unwrap();
                serde_json::from_str::<Value>(&line).unwrap()
            });
            let body = json!({"op":"askpass","prompt":"a","ok":true,"value":"s3\"cret"});
            let result = answer_on(ours, &body);
            assert_eq!(result.is_ok(), works);
            assert!(result.err().is_none_or(|e| !format!("{e:#}").contains("s3")));
            assert_eq!(plugin.join().unwrap(), json!({"id":"a","ok":true,"value":"s3\"cret","keep":""}));
        }
    }
}

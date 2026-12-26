//! Token use by day, for every project and account: read from the session logs Claude Code and
//! Codex keep, and saved by TJ, because Claude Code deletes its logs after about 30 days.
//!
//! [`scan`] reads only what the logs gained since the last time and adds it to the saved file
//! (`usage-history/<host name>.json`), which holds three things, written together so they always
//! agree:
//!
//! - `buckets`: tokens by day, account, folder and model (and what else changes their price).
//!   They only ever grow: a log that's gone takes nothing with it.
//! - `seen`: the responses counted lately. Claude Code repeats a response on several lines, with
//!   the output count growing, and a resumed or forked session copies old ones to a new file.
//! - `files`: how far each log was read.
//!
//! Costs aren't saved. They're worked out from the tokens when shown, at today's list prices.
//! Antigravity isn't covered: it keeps token counts only in its own undocumented databases.

use std::{
    borrow::Cow,
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Seek as _, SeekFrom, Write as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::Context as _;
use chrono::{DateTime, Days, Local, NaiveDate, Utc};
use memchr::memmem;
use serde::{Deserialize, Serialize};

use crate::agent::pricing::{self, Tokens};
use crate::store::{Accounts, Paths};

const VERSION: u32 = 1;
/// Responses from longer ago aren't read. More than the view's 90 days.
const READ_DAYS: u64 = 100;
/// How long counted responses are remembered: longer than they are read, so a clock or time zone
/// change can't have one counted again.
const SEEN_DAYS: u64 = 120;
/// Longer lines are skipped rather than held in memory. A response's line is a few MB at most.
const MAX_LINE: usize = 32 * 1024 * 1024;
/// Prompt sizes a price can step up at. A bucket keeps the last one its prompts were over, so the
/// dearer price can be told later.
const PROMPT_STEPS: [u64; 5] = [100_000, 128_000, 200_000, 256_000, 272_000];
const CODEX: &str = "codex";
const UNKNOWN_MODEL: &str = "unknown model";

// ---------- what's saved ----------

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Key {
    day: NaiveDate,
    /// `claude:<config directory>` or `codex`.
    account: String,
    /// The repository's main checkout, or the session's folder outside one.
    folder: String,
    model: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fast: bool,
    /// The last of [`PROMPT_STEPS`] the prompts were over; 0 for none.
    #[serde(default)]
    over: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Bucket {
    #[serde(flatten)]
    key: Key,
    #[serde(flatten)]
    tokens: Tokens,
}

/// A counted response: its bucket, and what was counted.
type Counted = (u32, [u64; 5]);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Cursor {
    size: u64,
    /// Nanoseconds since the epoch.
    modified: i64,
    inode: u64,
    /// The end of the last whole line read.
    offset: u64,
    /// The session's folder, resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex: Option<CodexState>,
}

/// Where a Codex log stands: its lines lean on the ones before them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct CodexState {
    session: String,
    model: Option<String>,
    /// The session's running total at the last `token_count`.
    total: Option<CodexUsage>,
    /// The log has `token_usage_record`s, which say the same as its `token_count`s and more.
    records: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    version: u32,
    buckets: Vec<Bucket>,
    seen: HashMap<u64, Counted>,
    files: BTreeMap<String, Cursor>,
}

struct History {
    saved: Saved,
    index: HashMap<Key, u32>,
    /// The oldest day read.
    from: NaiveDate,
}

fn to_array(t: Tokens) -> [u64; 5] {
    [t.input, t.output, t.cache_read, t.cache_write, t.cache_write_hour]
}

fn from_array([input, output, cache_read, cache_write, cache_write_hour]: [u64; 5]) -> Tokens {
    Tokens { input, output, cache_read, cache_write, cache_write_hour }
}

fn zip(a: Tokens, b: Tokens, f: impl Fn(u64, u64) -> u64) -> Tokens {
    let (a, b) = (to_array(a), to_array(b));
    from_array(std::array::from_fn(|ix| f(a[ix], b[ix])))
}

fn prompt_step(prompt: u64) -> u64 {
    PROMPT_STEPS.into_iter().rfind(|step| prompt > *step).unwrap_or(0)
}

impl History {
    /// A missing file starts empty. One that can't be read as history is moved aside, never
    /// overwritten; one from a newer TJ is left alone.
    fn load(file: &Path, today: NaiveDate) -> anyhow::Result<Self> {
        let saved = match fs::read(file) {
            Ok(text) => {
                #[derive(Deserialize)]
                struct Version {
                    version: u32,
                }
                let version = serde_json::from_slice::<Version>(&text).map(|v| v.version);
                if let Ok(version) = version {
                    anyhow::ensure!(version <= VERSION, "{} was saved by a newer TJ", file.display());
                }
                match serde_json::from_slice(&text) {
                    Ok(saved) => saved,
                    Err(err) => {
                        let aside = file.with_extension(format!("json.unreadable-{}", crate::store::now()));
                        eprintln!("tj: moving {} to {}: {err}", file.display(), aside.display());
                        fs::rename(file, aside)?;
                        Saved::default()
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Saved::default(),
            Err(err) => return Err(err).with_context(|| format!("reading {}", file.display())),
        };
        let index = saved.buckets.iter().enumerate().map(|(ix, b)| (b.key.clone(), ix as u32)).collect();
        Ok(Self { saved, index, from: today - Days::new(READ_DAYS) })
    }

    fn save(&mut self, file: &Path, today: NaiveDate) -> anyhow::Result<()> {
        let oldest = today - Days::new(SEEN_DAYS);
        let buckets = &self.saved.buckets;
        self.saved.seen.retain(|_, (bucket, _)| buckets.get(*bucket as usize).is_some_and(|b| b.key.day >= oldest));
        self.saved.version = VERSION;
        fs::create_dir_all(file.parent().context("no folder")?)?;
        let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
        let mut out = BufWriter::new(File::create(&tmp)?);
        serde_json::to_writer(&mut out, &self.saved)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        Ok(fs::rename(&tmp, file)?)
    }

    fn bucket(&mut self, key: Key) -> u32 {
        if let Some(ix) = self.index.get(&key) {
            return *ix;
        }
        let ix = self.saved.buckets.len() as u32;
        self.saved.buckets.push(Bucket { key: key.clone(), tokens: Tokens::default() });
        self.index.insert(key, ix);
        ix
    }

    /// Count a response once. Seen again with more tokens (Claude Code logs it as it streams), it
    /// counts the larger numbers, on the day and project it first counted for.
    fn count(&mut self, id: u64, mut key: Key, mut tokens: Tokens) {
        if key.day < self.from || tokens == Tokens::default() {
            return;
        }
        if let Some((bucket, before)) = self.saved.seen.get(&id).copied() {
            let before = from_array(before);
            tokens = zip(before, tokens, u64::max);
            if tokens == before {
                return;
            }
            let Some(old) = self.saved.buckets.get_mut(bucket as usize) else { return };
            old.tokens = zip(old.tokens, before, u64::saturating_sub);
            key = Key { model: key.model, fast: key.fast || old.key.fast, ..old.key.clone() };
        }
        key.over = prompt_step(tokens.prompt());
        let ix = self.bucket(key);
        let bucket = &mut self.saved.buckets[ix as usize];
        bucket.tokens = zip(bucket.tokens, tokens, u64::saturating_add);
        self.saved.seen.insert(id, (ix, to_array(tokens)));
    }
}

/// The same for the same parts in every version of TJ, as it's saved.
fn hash(parts: &[&str]) -> u64 {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(std::array::from_fn(|ix| digest[ix]))
}

fn local_day(at: DateTime<Utc>) -> NaiveDate {
    at.with_timezone(&Local).date_naive()
}

// ---------- the logs' lines ----------

#[derive(Deserialize)]
struct ClaudeLine<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    timestamp: Option<DateTime<Utc>>,
    #[serde(borrow, rename = "requestId")]
    request: Option<Cow<'a, str>>,
    #[serde(borrow)]
    uuid: Option<Cow<'a, str>>,
    #[serde(borrow)]
    message: Option<ClaudeMessage<'a>>,
}

#[derive(Deserialize)]
struct ClaudeMessage<'a> {
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
    speed: Option<String>,
}

#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct CwdLine<'a> {
    #[serde(borrow)]
    cwd: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct CodexLine<'a> {
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    timestamp: Option<DateTime<Utc>>,
    #[serde(borrow)]
    payload: CodexPayload<'a>,
}

#[derive(Deserialize)]
struct CodexPayload<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    cwd: Option<Cow<'a, str>>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    response_id: Option<Cow<'a, str>>,
    usage: Option<CodexUsage>,
    token_usage: Option<CodexUsage>,
    #[serde(borrow)]
    guardian: Option<Guardian<'a>>,
    info: Option<CodexInfo>,
}

#[derive(Deserialize)]
struct Guardian<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct CodexInfo {
    total_token_usage: CodexUsage,
    last_token_usage: Option<CodexUsage>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct CodexUsage {
    /// The whole prompt, cached or not.
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_write_input_tokens: u64,
    /// Reasoning included.
    output_tokens: u64,
}

impl CodexUsage {
    fn tokens(self) -> Tokens {
        Tokens {
            input: self.input_tokens.saturating_sub(self.cached_input_tokens + self.cache_write_input_tokens),
            output: self.output_tokens,
            cache_read: self.cached_input_tokens,
            cache_write: self.cache_write_input_tokens,
            cache_write_hour: 0,
        }
    }

    fn since(self, before: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_sub(before.input_tokens),
            cached_input_tokens: self.cached_input_tokens.saturating_sub(before.cached_input_tokens),
            cache_write_input_tokens: self.cache_write_input_tokens.saturating_sub(before.cache_write_input_tokens),
            output_tokens: self.output_tokens.saturating_sub(before.output_tokens),
        }
    }
}

// ---------- reading ----------

#[derive(Clone, Debug, PartialEq, Eq)]
enum Agent {
    Claude,
    Codex,
}

/// A folder of session logs, and the account they're from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Source {
    agent: Agent,
    account: String,
    dir: PathBuf,
}

/// Each Claude account's logs (once per config directory), and Codex's. A config directory TJ has no
/// account for, such as one an account has since moved out of, still has its use.
fn sources(accounts: &Accounts, home: &Path) -> Vec<Source> {
    let mut sources: Vec<Source> = Vec::new();
    let mut claude: Vec<PathBuf> = accounts.accounts.iter().map(|a| claude_dir(a, home)).collect();
    let mut others: Vec<PathBuf> = fs::read_dir(home)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name == ".claude" || name.starts_with(".claude-") || name.starts_with(".claude_")
        })
        .map(|e| real(e.path()))
        .filter(|dir| dir.join("projects").is_dir())
        .collect();
    others.sort();
    claude.extend(others);
    for dir in claude {
        let account = claude_account(&dir);
        if !sources.iter().any(|s| s.account == account) {
            sources.push(Source { agent: Agent::Claude, account, dir: dir.join("projects") });
        }
    }
    let codex = std::env::var_os("CODEX_HOME")
        .filter(|_| home == crate::store::home_dir())
        .map_or_else(|| home.join(".codex"), PathBuf::from);
    for dir in ["sessions", "archived_sessions"] {
        sources.push(Source { agent: Agent::Codex, account: CODEX.into(), dir: codex.join(dir) });
    }
    sources
}

fn real(dir: PathBuf) -> PathBuf {
    dir.canonicalize().unwrap_or(dir)
}

fn claude_dir(account: &crate::store::Account, home: &Path) -> PathBuf {
    real(account.config_path(home).unwrap_or_else(|| home.join(".claude")))
}

/// How the history names the account with this config directory.
fn claude_account(dir: &Path) -> String {
    format!("claude:{}", dir.display())
}

/// The `.jsonl` files under `dir`. Links aren't followed.
fn logs(dir: &Path, out: &mut Vec<(PathBuf, fs::Metadata)>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if kind.is_dir() {
            logs(&path, out);
        } else if kind.is_file()
            && path.extension().is_some_and(|e| e == "jsonl")
            && let Ok(meta) = entry.metadata()
        {
            out.push((path, meta));
        }
    }
}

/// Read one line into `line`, without its end. Gives the bytes read and whether the line is
/// whole. One over [`MAX_LINE`] comes back empty.
fn read_line(from: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<(u64, bool)> {
    line.clear();
    let (mut read, mut too_long) = (0, false);
    loop {
        let chunk = from.fill_buf()?;
        if chunk.is_empty() {
            return Ok((read, false));
        }
        let end = memchr::memchr(b'\n', chunk);
        let part = &chunk[..end.unwrap_or(chunk.len())];
        too_long |= line.len() + part.len() > MAX_LINE;
        if too_long {
            line.clear();
        } else {
            line.extend_from_slice(part);
        }
        let used = part.len() + usize::from(end.is_some());
        from.consume(used);
        read += used as u64;
        if end.is_some() {
            return Ok((read, true));
        }
    }
}

/// The repository `folder` belongs to, as its main checkout, so a linked worktree or a subfolder
/// counts for its project; `folder` itself outside one. A folder that's gone (a worktree since
/// removed) goes by its nearest parent that's left.
fn project_folder(folder: &Path, home: &Path) -> PathBuf {
    for dir in folder.ancestors() {
        // Dotfiles kept in a repository at the home folder don't make everything in it one project.
        if dir == home && folder != home {
            break;
        }
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return dir.to_path_buf();
        }
        if let Some(root) = linked_checkout(dir, &dot_git) {
            return root;
        }
    }
    folder.to_path_buf()
}

/// The main checkout of the linked worktree at `dir`. A submodule has a `.git` file too, but is
/// its own project.
fn linked_checkout(dir: &Path, dot_git: &Path) -> Option<PathBuf> {
    let pointer = fs::read_to_string(dot_git).ok()?;
    let git_dir = dir.join(pointer.trim().strip_prefix("gitdir:")?.trim());
    let Ok(common) = fs::read_to_string(git_dir.join("commondir")) else { return Some(dir.to_path_buf()) };
    let common = git_dir.join(common.trim()).canonicalize().ok()?;
    match common.file_name() {
        Some(name) if name == ".git" => common.parent().map(Path::to_path_buf),
        // A bare repository has no main checkout.
        _ => Some(common),
    }
}

/// Finds the lines worth parsing.
struct Finders {
    usage: memmem::Finder<'static>,
    assistant: memmem::Finder<'static>,
    cwd: memmem::Finder<'static>,
    codex: [memmem::Finder<'static>; 5],
}

struct Reader<'a> {
    history: &'a mut History,
    home: &'a Path,
    day: fn(DateTime<Utc>) -> NaiveDate,
    find: Finders,
    /// Folders already resolved.
    folders: HashMap<String, String>,
}

impl<'a> Reader<'a> {
    fn new(history: &'a mut History, home: &'a Path, day: fn(DateTime<Utc>) -> NaiveDate) -> Self {
        let find = Finders {
            usage: memmem::Finder::new(b"\"usage\""),
            assistant: memmem::Finder::new(b"\"assistant\""),
            cwd: memmem::Finder::new(b"\"cwd\""),
            codex: ["session_meta", "turn_context", "token_count", "token_usage_record", "raw_response_completed"]
                .map(memmem::Finder::new),
        };
        Self { history, home, day, find, folders: HashMap::new() }
    }

    fn folder(&mut self, cwd: &str) -> String {
        if let Some(folder) = self.folders.get(cwd) {
            return folder.clone();
        }
        let folder = project_folder(Path::new(cwd), self.home).to_string_lossy().into_owned();
        self.folders.insert(cwd.to_string(), folder.clone());
        folder
    }

    /// Read what `path` gained since last time. False if that was nothing.
    fn file(&mut self, source: &Source, path: &Path, meta: &fs::Metadata) -> io::Result<bool> {
        let name = path.to_string_lossy().into_owned();
        let modified = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
        let mut cursor = self.history.saved.files.get(&name).cloned().unwrap_or_default();
        if (cursor.size, cursor.modified, cursor.inode) == (meta.len(), modified, meta.ino()) {
            return Ok(false);
        }
        if cursor.inode != meta.ino() || meta.len() < cursor.offset {
            // Another file under the same name: from the top. What's counted stays counted once.
            cursor = Cursor::default();
        }
        let mut from = BufReader::with_capacity(256 * 1024, File::open(path)?);
        from.seek(SeekFrom::Start(cursor.offset))?;
        let mut line = Vec::new();
        loop {
            let (read, whole) = read_line(&mut from, &mut line)?;
            // A last line still being written is read again when it's whole. If it can already be
            // parsed it counts now, and only once.
            match source.agent {
                Agent::Claude => self.claude_line(&line, source, &mut cursor),
                Agent::Codex => self.codex_line(&line, source, &mut cursor),
            }
            if !whole {
                break;
            }
            cursor.offset += read;
        }
        (cursor.size, cursor.modified, cursor.inode) = (meta.len(), modified, meta.ino());
        self.history.saved.files.insert(name, cursor);
        Ok(true)
    }

    fn claude_line(&mut self, line: &[u8], source: &Source, cursor: &mut Cursor) {
        // The session's own folder; the agent may move to others later.
        if cursor.folder.is_none()
            && self.find.cwd.find(line).is_some()
            && let Ok(CwdLine { cwd: Some(cwd) }) = serde_json::from_slice(line)
        {
            cursor.folder = Some(self.folder(&cwd));
        }
        if self.find.usage.find(line).is_none() || self.find.assistant.find(line).is_none() {
            return;
        }
        // A subagent's result repeats its usage on a `user` line; its own log has the responses.
        let Ok(ClaudeLine { kind: Some(kind), timestamp: Some(at), request, uuid, message: Some(message) }) =
            serde_json::from_slice(line)
        else {
            return;
        };
        let (Some(usage), Some(model)) = (message.usage, message.model) else { return };
        // `<synthetic>` is Claude Code's own text, such as an error; no model wrote it.
        if kind != "assistant" || model.starts_with('<') {
            return;
        }
        let Some(message_id) = message.id.or(uuid) else { return };
        let written = usage.cache_creation_input_tokens.unwrap_or(0);
        let hour = usage.cache_creation.and_then(|c| c.ephemeral_1h_input_tokens).unwrap_or(0).min(written);
        let tokens = Tokens {
            input: usage.input_tokens.unwrap_or(0),
            output: usage.output_tokens.unwrap_or(0),
            cache_read: usage.cache_read_input_tokens.unwrap_or(0),
            cache_write: written - hour,
            cache_write_hour: hour,
        };
        let key = Key {
            day: (self.day)(at),
            account: source.account.clone(),
            folder: cursor.folder.clone().unwrap_or_default(),
            model: model.into_owned(),
            fast: usage.speed.as_deref() == Some("fast"),
            over: 0,
        };
        self.history.count(hash(&["claude", &message_id, request.as_deref().unwrap_or("")]), key, tokens);
    }

    fn codex_line(&mut self, line: &[u8], source: &Source, cursor: &mut Cursor) {
        if !self.find.codex.iter().any(|f| f.find(line).is_some()) {
            return;
        }
        let Ok(CodexLine { kind, timestamp, payload }) = serde_json::from_slice(line) else { return };
        let state = cursor.codex.get_or_insert_default();
        let event = if kind == "event_msg" { payload.kind.as_deref().unwrap_or("") } else { &kind };
        let mut model = state.model.clone();
        let (id, tokens) = match event {
            "session_meta" => {
                if state.session.is_empty() {
                    state.session = payload.id.unwrap_or_default().into_owned();
                }
                if let (None, Some(cwd)) = (&cursor.folder, payload.cwd) {
                    cursor.folder = Some(self.folder(&cwd));
                }
                return;
            }
            "turn_context" => {
                state.model = payload.model.map(Cow::into_owned).or(state.model.take());
                return;
            }
            // Every response, those that compact the conversation too.
            "token_usage_record" => {
                state.records = true;
                let (Some(id), Some(usage)) = (payload.response_id, payload.usage) else { return };
                (hash(&["codex", &id]), usage.tokens())
            }
            // An automatic reviewer's response. It's in the reviewer's own log as well, if it has one.
            "raw_response_completed" => {
                let (Some(id), Some(usage)) = (payload.response_id, payload.token_usage) else { return };
                model = payload.guardian.and_then(|g| g.model).map(Cow::into_owned).or(model);
                (hash(&["codex", &id]), usage.tokens())
            }
            // Older logs only have these: a running total, sometimes repeated, and the last
            // response's part of it.
            "token_count" => {
                let Some(CodexInfo { total_token_usage: total, last_token_usage: last }) = payload.info else {
                    return;
                };
                let before = state.total.replace(total);
                if state.records || before == Some(total) {
                    return;
                }
                let usage = last.unwrap_or_else(|| total.since(before.unwrap_or_default()));
                let at = format!("{}/{}/{}", total.input_tokens, total.cached_input_tokens, total.output_tokens);
                (hash(&["codex-total", &state.session, &at]), usage.tokens())
            }
            _ => return,
        };
        let Some(at) = timestamp else { return };
        let key = Key {
            day: (self.day)(at),
            account: source.account.clone(),
            folder: cursor.folder.clone().unwrap_or_default(),
            model: model.unwrap_or_else(|| UNKNOWN_MODEL.into()),
            fast: false,
            over: 0,
        };
        self.history.count(id, key, tokens);
    }
}

/// Add what the logs gained to the saved history. False if that was nothing.
fn update(
    history: &mut History,
    sources: &[Source],
    home: &Path,
    day: fn(DateTime<Utc>) -> NaiveDate,
) -> anyhow::Result<bool> {
    let from = history.from;
    let mut files = Vec::new();
    for source in sources {
        let mut found = Vec::new();
        logs(&source.dir, &mut found);
        files.extend(found.into_iter().map(|(path, meta)| (source, path, meta)));
    }
    let known = history.saved.files.len();
    let present: HashSet<String> = files.iter().map(|(_, path, _)| path.to_string_lossy().into_owned()).collect();
    history.saved.files.retain(|name, _| present.contains(name) || Path::new(name).exists());
    let mut changed = history.saved.files.len() != known;
    // Oldest first, so what a fork copied counts for the session it came from.
    files.retain(|(_, _, meta)| meta.modified().is_ok_and(|at| day(at.into()) >= from));
    files.sort_by(|(_, a, x), (_, b, y)| (x.mtime(), x.mtime_nsec(), a).cmp(&(y.mtime(), y.mtime_nsec(), b)));
    let mut reader = Reader::new(history, home, day);
    for (source, path, meta) in &files {
        match reader.file(source, path, meta) {
            Ok(read) => changed |= read,
            // Deleted since it was listed, or not readable: the next scan tries again.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => eprintln!("tj: couldn't read {}: {err}", path.display()),
        }
    }
    Ok(changed)
}

/// Bring the saved history up to date with the logs, and return it ready to show. Blocking: it
/// reads every log the first time.
pub fn scan(paths: &Paths, home: &Path) -> anyhow::Result<Snapshot> {
    let accounts = Accounts::load_or_create(paths, home)?;
    let file = paths.usage_history_file();
    let today = Local::now().date_naive();
    let mut history = History::load(&file, today)?;
    if update(&mut history, &sources(&accounts, home), home, local_day)? || !file.exists() {
        history.save(&file, today)?;
    } else {
        // Its time says when the logs were last read.
        File::options().write(true).open(&file)?.set_modified(SystemTime::now())?;
    }
    let names = Names { accounts: &accounts, projects: projects(paths, home), home };
    Ok(Snapshot::new(&history.saved.buckets, &names))
}

/// How long ago the logs were last read; `None` for never.
pub fn age(paths: &Paths) -> Option<Duration> {
    let at = paths.usage_history_file().metadata().and_then(|m| m.modified()).ok()?;
    Some(SystemTime::now().duration_since(at).unwrap_or_default())
}

// ---------- names ----------

#[derive(Deserialize)]
struct Project {
    id: String,
    name: String,
    path: PathBuf,
    /// Its repository's main checkout.
    #[serde(skip)]
    root: PathBuf,
}

/// TJ's projects, as saved.
fn projects(paths: &Paths, home: &Path) -> Vec<Project> {
    let entries = fs::read_dir(paths.projects_dir()).into_iter().flatten().flatten();
    let mut projects: Vec<Project> = entries
        .filter(|e| e.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
        .map(|p: Project| Project { root: project_folder(&p.path, home), ..p })
        .collect();
    projects.sort_by(|a, b| (a.path.components().count(), &a.id).cmp(&(b.path.components().count(), &b.id)));
    projects
}

struct Names<'a> {
    accounts: &'a Accounts,
    projects: Vec<Project>,
    home: &'a Path,
}

fn folder_name(path: &Path) -> String {
    path.file_name().map_or_else(|| "Unknown folder".into(), |name| name.to_string_lossy().into_owned())
}

impl Names<'_> {
    /// The TJ project a folder belongs to: the one there, a worktree of the same repository, or
    /// the closest one it's inside. Its own name otherwise.
    fn project(&self, folder: &str) -> Entry {
        let path = Path::new(folder);
        let inside = |p: &&Project| p.path != self.home && p.path.parent().is_some() && path.starts_with(&p.path);
        let found = (self.projects.iter().find(|p| p.path == path))
            .or_else(|| self.projects.iter().find(|p| p.root == path))
            .or_else(|| self.projects.iter().rfind(inside));
        match found {
            Some(p) => Entry { key: p.id.clone(), label: p.name.clone(), place: folder_name_of_parent(&p.path) },
            None => Entry { key: folder.into(), label: folder_name(path), place: folder_name_of_parent(path) },
        }
    }

    fn account(&self, account: &str) -> Entry {
        let Some(dir) = account.strip_prefix("claude:") else {
            return Entry { key: account.into(), label: "Codex".into(), place: String::new() };
        };
        let named = self.accounts.accounts.iter().find(|a| claude_dir(a, self.home) == Path::new(dir));
        // One TJ has no account for goes by its folder.
        let name = named.map_or_else(|| folder_name(Path::new(dir)), |a| a.name.clone());
        Entry { key: account.into(), label: format!("Claude · {name}"), place: String::new() }
    }

    fn model(&self, model: &str) -> Entry {
        Entry { key: model.into(), label: model_name(model), place: String::new() }
    }
}

/// "claude-opus-5-5" -> "Opus 5.5"; other makers' models go by their ids.
pub fn model_name(model: &str) -> String {
    if model.starts_with("claude-") { crate::thread::short_model(model) } else { model.to_string() }
}

fn folder_name_of_parent(path: &Path) -> String {
    path.parent().map(folder_name).unwrap_or_default()
}

// ---------- what's shown ----------

/// What the bars and the table are split by, and what can be filtered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    Project,
    Account,
    Model,
}

impl Split {
    pub const ALL: [Split; 3] = [Split::Project, Split::Account, Split::Model];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    Cost,
    Tokens,
}

/// A project, account or model.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub key: String,
    pub label: String,
    /// Tells two of the same name apart.
    place: String,
}

#[derive(Clone, Debug)]
struct Row {
    day: NaiveDate,
    /// An index into the snapshot's entries, by [`Split`].
    entries: [usize; 3],
    tokens: Tokens,
    model: String,
    fast: bool,
    over: u64,
}

/// The history with TJ's names for its accounts and projects.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    rows: Vec<Row>,
    /// By [`Split`]; the ones with the most tokens first.
    entries: [Vec<Entry>; 3],
}

impl Snapshot {
    fn new(buckets: &[Bucket], names: &Names) -> Self {
        let mut found: [HashMap<&str, Entry>; 3] = Default::default();
        let mut used: [HashMap<String, u64>; 3] = Default::default();
        let buckets: Vec<&Bucket> = buckets.iter().filter(|b| b.tokens != Tokens::default()).collect();
        for b in &buckets {
            let raw = [&b.key.folder, &b.key.account, &b.key.model];
            for (ix, raw) in raw.into_iter().enumerate() {
                let entry = found[ix].entry(raw).or_insert_with(|| match Split::ALL[ix] {
                    Split::Project => names.project(raw),
                    Split::Account => names.account(raw),
                    Split::Model => names.model(raw),
                });
                *used[ix].entry(entry.key.clone()).or_default() += b.tokens.total();
            }
        }
        let entries: [Vec<Entry>; 3] = std::array::from_fn(|ix| {
            let mut entries: Vec<Entry> = Vec::new();
            for entry in found[ix].values() {
                if !entries.iter().any(|e| e.key == entry.key) {
                    entries.push(entry.clone());
                }
            }
            entries.sort_by_key(|e| (Reverse(used[ix][&e.key]), e.key.clone()));
            let mut labels: HashMap<String, usize> = HashMap::new();
            for entry in &entries {
                *labels.entry(entry.label.clone()).or_default() += 1;
            }
            for entry in entries.iter_mut().filter(|e| labels[&e.label] > 1 && !e.place.is_empty()) {
                entry.label = format!("{} ({})", entry.label, entry.place);
            }
            entries
        });
        let rows = buckets
            .iter()
            .map(|b| {
                let raw = [&b.key.folder, &b.key.account, &b.key.model];
                let position = |ix: usize| {
                    let key = &found[ix][raw[ix].as_str()].key;
                    entries[ix].iter().position(|e| e.key == *key).unwrap_or(0)
                };
                Row {
                    day: b.key.day,
                    entries: std::array::from_fn(position),
                    tokens: b.tokens,
                    model: b.key.model.clone(),
                    fast: b.key.fast,
                    over: b.key.over,
                }
            })
            .collect();
        Self { rows, entries }
    }

    /// Every project, account or model there is, the ones with the most tokens first.
    pub fn entries(&self, split: Split) -> &[Entry] {
        &self.entries[split as usize]
    }
}

/// Which days and rows to show. `filters` are entry keys, by [`Split`].
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub last: NaiveDate,
    pub days: usize,
    pub split: Split,
    pub measure: Measure,
    pub filters: [Option<String>; 3],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Total {
    pub tokens: Tokens,
    /// Of the tokens that have a price.
    pub cost: f64,
    /// Tokens on models with no known price.
    pub unpriced: u64,
}

impl Total {
    fn add(&mut self, tokens: Tokens, cost: Option<f64>) {
        self.tokens = zip(self.tokens, tokens, u64::saturating_add);
        match cost {
            Some(cost) => self.cost += cost,
            None => self.unpriced += tokens.total(),
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.tokens = zip(self.tokens, other.tokens, u64::saturating_add);
        self.cost += other.cost;
        self.unpriced += other.unpriced;
    }

    pub fn value(&self, measure: Measure) -> f64 {
        match measure {
            Measure::Cost => self.cost,
            Measure::Tokens => self.tokens.total() as f64,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tokens == Tokens::default()
    }

    /// Nothing in it has a price, so its cost isn't $0 but unknown.
    pub fn is_unpriced(&self) -> bool {
        self.unpriced > 0 && self.unpriced == self.tokens.total()
    }
}

/// A line of the table: a project, account or model over the range.
#[derive(Clone, Debug, PartialEq)]
pub struct Ranked {
    pub key: String,
    pub label: String,
    pub total: Total,
    /// Its colour: a slot below [`SERIES`]. Those without one are drawn together as "Other".
    pub slot: Option<usize>,
}

/// How many of a split's entries get a colour of their own.
pub const SERIES: usize = 6;

/// A day's bar.
#[derive(Clone, Debug, PartialEq)]
pub struct Day {
    pub day: NaiveDate,
    pub total: Total,
    /// By colour slot, with the rest ("Other") last.
    pub slots: [Total; SERIES + 1],
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub days: Vec<Day>,
    /// Most first.
    pub ranked: Vec<Ranked>,
    pub total: Total,
    /// The first day there's anything saved for, with these filters.
    pub since: Option<NaiveDate>,
    /// The models without a price, by name.
    pub unpriced: Vec<String>,
}

impl Report {
    pub fn new(snapshot: &Snapshot, query: &Query) -> Self {
        let first = query.last - Days::new(query.days.saturating_sub(1) as u64);
        let split = query.split as usize;
        let filters: [Option<Option<usize>>; 3] = std::array::from_fn(|ix| {
            query.filters[ix].as_ref().map(|key| snapshot.entries[ix].iter().position(|e| e.key == *key))
        });
        let kept = |row: &&Row| filters.iter().zip(row.entries).all(|(f, entry)| f.is_none_or(|f| f == Some(entry)));
        let mut totals = vec![Total::default(); snapshot.entries[split].len()];
        let (mut total, mut unpriced) = (Total::default(), Vec::new());
        let mut in_range = Vec::new();
        for row in snapshot.rows.iter().filter(kept).filter(|r| r.day >= first && r.day <= query.last) {
            let cost = pricing::token_cost(&row.model, &row.tokens, row.over + 1, row.fast);
            let name = &snapshot.entries[Split::Model as usize][row.entries[Split::Model as usize]].label;
            if cost.is_none() && !unpriced.contains(name) {
                unpriced.push(name.clone());
            }
            totals[row.entries[split]].add(row.tokens, cost);
            total.add(row.tokens, cost);
            in_range.push((row, cost));
        }
        let mut order: Vec<usize> = (0..totals.len()).filter(|ix| !totals[*ix].is_empty()).collect();
        order.sort_by(|a, b| {
            let rank = |ix: &usize| (totals[*ix].value(query.measure), totals[*ix].tokens.total() as f64);
            rank(b).partial_cmp(&rank(a)).unwrap_or(std::cmp::Ordering::Equal)
        });
        let slots = slots(&order, totals.len());
        let mut days: Vec<Day> = first
            .iter_days()
            .take(query.days)
            .map(|day| Day { day, total: Total::default(), slots: Default::default() })
            .collect();
        for (row, cost) in in_range {
            let day = &mut days[(row.day - first).num_days() as usize];
            day.total.add(row.tokens, cost);
            day.slots[slots[row.entries[split]].unwrap_or(SERIES)].add(row.tokens, cost);
        }
        let ranked = order
            .into_iter()
            .map(|ix| {
                let Entry { key, label, .. } = snapshot.entries[split][ix].clone();
                Ranked { key, label, total: totals[ix], slot: slots[ix] }
            })
            .collect();
        let since = snapshot.rows.iter().filter(kept).map(|r| r.day).min();
        Self { days, ranked, total, since, unpriced }
    }
}

/// Colour slots for the first [`SERIES`] of `order`. An entry's own slot comes from its place among
/// all `entries`, so a filter or another range doesn't repaint it; one whose slot is taken gets
/// the next free one.
fn slots(order: &[usize], entries: usize) -> Vec<Option<usize>> {
    let mut slots = vec![None; entries];
    let mut top: Vec<usize> = order.iter().copied().take(SERIES).collect();
    top.sort_unstable();
    let mut taken = [false; SERIES];
    for ix in top {
        let slot = (0..SERIES).map(|n| (ix + n) % SERIES).find(|s| !taken[*s]);
        if let Some(slot) = slot {
            taken[slot] = true;
            slots[ix] = Some(slot);
        }
    }
    slots
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A home folder with one Claude account and Codex, and a project `app` in TJ.
    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        paths: Paths,
    }

    const MODEL: &str = "claude-opus-5-5";
    const SESSION: &str = ".claude/projects/-app/one.jsonl";
    const ROLLOUT: &str = ".codex/sessions/2026/01/01/rollout-one.jsonl";

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let paths = Paths::in_dir(&home.join("tj"));
            let fixture = Self { _temp: temp, home, paths };
            fs::create_dir_all(fixture.home.join("app/.git")).unwrap();
            fixture.write(
                "tj/data/projects/p1.json",
                &json!({"id": "p1", "name": "App", "path": fixture.home.join("app")}).to_string(),
            );
            fixture
        }

        fn write(&self, file: &str, text: &str) {
            let file = self.home.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        fn append(&self, file: &str, text: &str) {
            self.write(file, &(fs::read_to_string(self.home.join(file)).unwrap_or_default() + text));
        }

        /// Scan, and give the whole history as (output tokens, all tokens).
        fn scan(&self) -> (u64, u64) {
            let total = self.report(Split::Project).total.tokens;
            (total.output, total.total())
        }

        fn report(&self, split: Split) -> Report {
            let snapshot = scan(&self.paths, &self.home).unwrap();
            Report::new(&snapshot, &query(split))
        }

        /// A line of a Claude Code log: a response from the session in `app`.
        fn response(&self, id: &str, output: u64) -> String {
            self.response_by(id, MODEL, output, &self.home.join("app"))
        }

        fn response_by(&self, id: &str, model: &str, output: u64, cwd: &Path) -> String {
            let line = json!({
                "type": "assistant", "cwd": cwd, "timestamp": Utc::now(), "requestId": format!("req-{id}"),
                "message": {"id": format!("msg-{id}"), "model": model, "usage": {
                    "input_tokens": 10, "output_tokens": output, "cache_read_input_tokens": 1000,
                    "cache_creation_input_tokens": 200, "speed": "standard",
                    "cache_creation": {"ephemeral_5m_input_tokens": 50, "ephemeral_1h_input_tokens": 150},
                }},
            });
            format!("{line}\n")
        }
    }

    fn query(split: Split) -> Query {
        Query { last: Local::now().date_naive(), days: 90, split, measure: Measure::Cost, filters: Default::default() }
    }

    /// What every response in the fixtures has besides its output.
    const PROMPT: u64 = 1210;

    fn codex(kind: &str, payload: serde_json::Value) -> String {
        format!("{}\n", json!({"timestamp": Utc::now(), "type": kind, "payload": payload}))
    }

    fn codex_usage(input: u64, cached: u64, output: u64) -> serde_json::Value {
        json!({"input_tokens": input, "cached_input_tokens": cached, "cache_write_input_tokens": 0,
            "output_tokens": output, "reasoning_output_tokens": 1, "total_tokens": input + output})
    }

    fn token_count(total: serde_json::Value, last: serde_json::Value) -> String {
        let info = json!({"total_token_usage": total, "last_token_usage": last});
        codex("event_msg", json!({"type": "token_count", "info": info}))
    }

    #[test]
    fn a_response_counts_once_wherever_it_is_repeated() {
        let f = Fixture::new();
        // Logged as it streams, then copied by a resumed session, and by a subagent's log.
        let (early, done) = (f.response("a", 3), f.response("a", 40));
        f.write(SESSION, &format!("{early}{done}{done}"));
        f.write(".claude/projects/-app/two.jsonl", &format!("{done}{}", f.response("b", 5)));
        f.write(".claude/projects/-app/one/subagents/agent-x.jsonl", &format!("{done}{}", f.response("c", 7)));
        // A tool result's copy of a subagent's usage, and text no model wrote.
        let result = f
            .response("d", 900)
            .replace("\"assistant\"", "\"user\"")
            .replace("{\"cwd\"", "{\"x\":\"assistant\",\"cwd\"");
        f.append(
            SESSION,
            &format!("{result}{}not json \"usage\" \"assistant\"\n", f.response_by("e", "<synthetic>", 900, &f.home)),
        );
        assert_eq!(f.scan(), (52, 52 + 3 * PROMPT));
        assert_eq!(f.scan(), (52, 52 + 3 * PROMPT), "again, with nothing new");
    }

    #[test]
    fn a_scan_reads_only_what_is_new_and_waits_for_a_half_written_line() {
        let f = Fixture::new();
        let (first, second) = (f.response("a", 1), f.response("b", 2));
        let (half, rest) = second.split_at(second.len() / 2);
        f.write(SESSION, &format!("{first}{half}"));
        assert_eq!(f.scan().0, 1);
        f.append(SESSION, rest);
        assert_eq!(f.scan().0, 3);
        // Whole but for its newline: it counts at once, and once.
        f.append(SESSION, f.response("c", 4).trim_end());
        assert_eq!(f.scan().0, 7);
        f.append(SESSION, &format!("\n{}", f.response("d", 8)));
        assert_eq!(f.scan().0, 15);
        // A response whose count grows after a scan.
        f.append(SESSION, &f.response("d", 9));
        assert_eq!(f.scan(), (16, 16 + 4 * PROMPT));

        // Only the added lines are read: an early one changed in place (same size) goes unseen.
        let text = fs::read_to_string(f.home.join(SESSION)).unwrap();
        let file = f.home.join(SESSION);
        let changed = text.replacen("msg-a", "msg-z", 1) + &f.response("e", 16);
        let mut same = File::options().write(true).open(&file).unwrap();
        same.write_all(changed.as_bytes()).unwrap();
        assert_eq!(f.scan().0, 32);
        // Written anew, it's read from the top, and still nothing counts twice.
        fs::remove_file(&file).unwrap();
        f.write(SESSION, &text);
        assert_eq!(f.scan().0, 32);
    }

    #[test]
    fn a_deleted_log_takes_nothing_with_it() {
        let f = Fixture::new();
        let text = f.response("a", 5);
        f.write(SESSION, &text);
        let before = f.scan();
        fs::remove_file(f.home.join(SESSION)).unwrap();
        assert_eq!(f.scan(), before);
        // What's left in a copy isn't counted anew.
        f.write(".claude/projects/-app/copy.jsonl", &text);
        assert_eq!(f.scan(), before);
        // Nor does the account going away.
        fs::remove_dir_all(f.home.join(".claude")).unwrap();
        assert_eq!(f.scan(), before);
    }

    #[test]
    fn an_unreadable_history_is_kept_aside_and_a_newer_one_left_alone() {
        let f = Fixture::new();
        f.write(SESSION, &f.response("a", 5));
        let file = f.paths.usage_history_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{\"version\":99}").unwrap();
        assert!(scan(&f.paths, &f.home).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"version\":99}");
        fs::write(&file, "half a fi").unwrap();
        assert_eq!(f.scan().0, 5);
        let kept = fs::read_dir(file.parent().unwrap()).unwrap().flatten();
        assert_eq!(kept.filter(|e| fs::read(e.path()).unwrap() == b"half a fi").count(), 1);
    }

    #[test]
    fn codex_totals_count_as_what_each_response_added() {
        let f = Fixture::new();
        let cwd = f.home.join("app");
        let start = codex("session_meta", json!({"id": "s1", "cwd": cwd}))
            + &codex("turn_context", json!({"model": "gpt-6-sol", "cwd": cwd}));
        // An older log: running totals, one of them repeated, one without the last response's part.
        let mut without_last = token_count(codex_usage(700, 300, 60), json!(null));
        f.write(
            ROLLOUT,
            &(start.clone()
                + &token_count(codex_usage(100, 0, 10), codex_usage(100, 0, 10))
                + &token_count(codex_usage(300, 100, 30), codex_usage(200, 100, 20))
                + &token_count(codex_usage(300, 100, 30), codex_usage(200, 100, 20))),
        );
        assert_eq!(f.scan(), (30, 330));
        f.append(ROLLOUT, &without_last);
        let tokens = f.report(Split::Model).total.tokens;
        assert_eq!((tokens.input, tokens.cache_read, tokens.output), (400, 300, 60));

        // A newer log also has each response by id, which its totals mustn't count again, and an
        // automatic reviewer's, which is in the reviewer's own log too.
        let record = |id: &str, usage| codex("token_usage_record", json!({"response_id": id, "usage": usage}));
        without_last = record("r1", codex_usage(100, 0, 10))
            + &token_count(codex_usage(100, 0, 10), codex_usage(100, 0, 10))
            + &record("compaction", codex_usage(50, 0, 5));
        let review = json!({"type": "raw_response_completed", "response_id": "r2",
            "guardian": {"model": "codex-auto-review"}, "token_usage": codex_usage(1000, 0, 7)});
        f.write(
            ".codex/sessions/2026/01/02/rollout-two.jsonl",
            &(start.replace("s1", "s2") + &without_last + &codex("event_msg", review)),
        );
        f.write(
            ".codex/archived_sessions/rollout-three.jsonl",
            &(start.replace("s1", "s3").replace("gpt-6-sol", "codex-auto-review")
                + &record("r2", codex_usage(1000, 0, 7))),
        );
        let report = f.report(Split::Model);
        assert_eq!(report.total.tokens.output, 60 + 10 + 5 + 7);
        assert_eq!(report.total.tokens.total(), 760 + 110 + 55 + 1007);
        // The reviewer's model has no price: it's named and its cost unknown, not nothing.
        assert_eq!(report.unpriced, ["codex-auto-review"]);
        assert_eq!(report.total.unpriced, 1007);
        assert!(report.total.cost > 0.0 && !report.total.is_unpriced());
        let review = report.ranked.iter().find(|r| r.key == "codex-auto-review").unwrap();
        assert!(review.total.is_unpriced());
        assert_eq!(f.report(Split::Account).ranked[0].label, "Codex");
    }

    #[test]
    fn a_day_is_the_local_one() {
        // 03:30 UTC is still the evening before, five hours behind.
        fn behind(at: DateTime<Utc>) -> NaiveDate {
            at.with_timezone(&chrono::FixedOffset::west_opt(5 * 3600).unwrap()).date_naive()
        }
        let f = Fixture::new();
        let now = Utc::now().format("\"timestamp\":\"%Y-").to_string();
        let at = |id: &str, time: &str| {
            let line: serde_json::Value = serde_json::from_str(&f.response(id, 1)).unwrap();
            let mut line = line;
            line["timestamp"] = json!(time);
            format!("{line}\n")
        };
        assert!(f.response("x", 1).contains(&now));
        let old = at("old", "2026-01-01T12:00:00Z");
        f.write(SESSION, &(at("a", "2026-06-02T03:30:00.000Z") + &at("b", "2026-06-02T05:30:00.000Z") + &old));
        let today = NaiveDate::from_ymd_opt(2026, 6, 3).unwrap();
        let mut history = History::load(Path::new("/nowhere/history.json"), today).unwrap();
        let accounts = Accounts::detect(&f.home);
        update(&mut history, &sources(&accounts, &f.home), &f.home, behind).unwrap();
        let days: Vec<String> = history.saved.buckets.iter().map(|b| b.key.day.to_string()).collect();
        assert_eq!(days, ["2026-06-01", "2026-06-02"], "and one older than is read isn't");
    }

    #[test]
    fn worktrees_and_subfolders_count_for_their_project() {
        let f = Fixture::new();
        f.write("app/.git/worktrees/wt/commondir", "../..\n");
        f.write("trees/wt/.git", &format!("gitdir: {}\n", f.home.join("app/.git/worktrees/wt").display()));
        fs::create_dir_all(f.home.join("app/src")).unwrap();
        for (ix, folder) in ["app", "app/src", "trees/wt", "app/.trees/removed", "other/thing"].iter().enumerate() {
            let line = f.response_by(&ix.to_string(), MODEL, 1, &f.home.join(folder));
            // The agent moving to another folder doesn't move its session.
            let moved = f.response_by(&format!("{ix}-moved"), MODEL, 1, &f.home);
            f.write(&format!(".claude/projects/-app/{ix}.jsonl"), &(line + &moved));
        }
        let report = f.report(Split::Project);
        let found: Vec<_> = report.ranked.iter().map(|r| (r.label.as_str(), r.total.tokens.output)).collect();
        assert_eq!(found, [("App", 8), ("thing", 2)]);
        // Filtered to one, the other is gone from every number.
        let snapshot = scan(&f.paths, &f.home).unwrap();
        let only = Query { filters: [Some("p1".into()), None, None], split: Split::Model, ..query(Split::Project) };
        let report = Report::new(&snapshot, &only);
        assert_eq!((report.total.tokens.output, report.ranked.len()), (8, 1));
        assert_eq!(report.days.len(), 90);
        assert_eq!(report.days[89].total, report.total);
        assert_eq!(report.since, Some(report.days[89].day));
    }

    #[test]
    fn a_config_folder_without_an_account_counts_under_its_own_name() {
        let f = Fixture::new();
        f.write(SESSION, &f.response("a", 5));
        assert_eq!(f.scan().0, 5);
        // It has no login, so it's no account, and it was made after TJ listed them.
        f.write(".claude-old/projects/-app/one.jsonl", &f.response("b", 3));
        let report = f.report(Split::Account);
        let found: Vec<_> = report.ranked.iter().map(|r| (r.label.as_str(), r.total.tokens.output)).collect();
        assert_eq!(found, [("Claude · Default", 5), ("Claude · .claude-old", 3)]);
    }

    #[test]
    fn costs_match_what_a_thread_shows() {
        let f = Fixture::new();
        // One prompt under and one over where Haiku's price steps up.
        let mut expected = 0.0;
        let mut text = String::new();
        for (id, cached) in [("a", 50_000), ("b", 150_000)] {
            let mut line: serde_json::Value =
                serde_json::from_str(&f.response_by(id, "claude-haiku-5-5", 500, &f.home.join("app"))).unwrap();
            line["message"]["usage"]["cache_read_input_tokens"] = json!(cached);
            line["message"]["usage"]["speed"] = json!("fast");
            expected += pricing::cost("claude-haiku-5-5", &line["message"]["usage"]).unwrap();
            text += &format!("{line}\n");
        }
        f.write(SESSION, &text);
        let report = f.report(Split::Account);
        assert!((report.total.cost - expected).abs() < 1e-9);
        assert_eq!(report.ranked[0].label, "Claude · Default");
    }

    #[test]
    fn a_colour_stays_with_its_entry() {
        assert_eq!(slots(&[0, 1, 2], 3), [Some(0), Some(1), Some(2)]);
        assert_eq!(slots(&[2, 0], 3), [Some(0), None, Some(2)], "a filter or another order repaints nothing");
        let many = slots(&(0..10).collect::<Vec<_>>(), 10);
        assert_eq!(many.iter().filter(|s| s.is_some()).count(), SERIES);
        assert_eq!(slots(&[7, 1], 10)[7], Some(2), "one whose slot is taken gets the next");
    }

    /// `cargo test --release -- --ignored live_usage_history --nocapture`: scan this machine's real
    /// logs into a throwaway folder, and print the times and totals.
    #[test]
    #[ignore = "reads this machine's session logs"]
    fn live_usage_history() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, home) = (Paths::in_dir(temp.path()), crate::store::home_dir());
        // TJ's own list of accounts and projects, copied, so nothing of TJ's is written to.
        let real = Paths::from_env();
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::create_dir_all(paths.projects_dir()).unwrap();
        fs::copy(real.accounts_file(), paths.accounts_file()).unwrap();
        for project in fs::read_dir(real.projects_dir()).unwrap().flatten() {
            fs::copy(project.path(), paths.projects_dir().join(project.file_name())).unwrap();
        }
        for pass in ["first", "second"] {
            let started = std::time::Instant::now();
            let snapshot = scan(&paths, &home).unwrap();
            println!("{pass} scan: {:?}, {} rows", started.elapsed(), snapshot.rows.len());
        }
        println!("saved: {} KB", paths.usage_history_file().metadata().unwrap().len() / 1024);
        let history = History::load(&paths.usage_history_file(), Local::now().date_naive()).unwrap();
        let mut by_model: BTreeMap<(bool, &str), (Tokens, u64)> = BTreeMap::new();
        for b in &history.saved.buckets {
            let entry = by_model.entry((b.key.account == CODEX, &b.key.model)).or_default();
            entry.0 = zip(entry.0, b.tokens, u64::saturating_add);
        }
        for (bucket, _) in history.saved.seen.values() {
            let key = &history.saved.buckets[*bucket as usize].key;
            by_model.get_mut(&(key.account == CODEX, &*key.model)).unwrap().1 += 1;
        }
        for ((codex, model), (tokens, responses)) in by_model {
            println!("{} {model} {responses} {:?}", if codex { "codex" } else { "claude" }, to_array(tokens));
        }
        let mut by_day: BTreeMap<NaiveDate, u64> = BTreeMap::new();
        for b in &history.saved.buckets {
            *by_day.entry(b.key.day).or_default() += b.tokens.total();
        }
        println!("days {}", hash(&[&format!("{by_day:?}")]));
        println!("by day {by_day:?}");
        pricing::load_saved(Duration::MAX);
        let snapshot = scan(&paths, &home).unwrap();
        println!("cost {:.4}", Report::new(&snapshot, &query(Split::Project)).total.cost);
        println!("{} projects, {} accounts", snapshot.entries[0].len(), snapshot.entries[1].len());
    }
}

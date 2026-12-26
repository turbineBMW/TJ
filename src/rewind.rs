//! Going back to an earlier message: what the thread, its agent and the project's files were
//! like before it was sent.
//!
//! TJ takes a snapshot of the checkout when a turn starts and when it ends, as a Git tree under
//! `refs/tj/<thread>/<turn>/`. That works for every agent, and for files changed by commands as
//! well as by edits. It uses an index file of its own, so the user's staged changes, branch,
//! stash and working tree are never involved. The refs point at trees, not commits, so they
//! stay out of `git log --all`, and Git doesn't push them.
//!
//! Going back only touches files this thread's own turns changed. A file something else changed
//! as well (the user, another thread) is listed as such and left alone unless it's picked.
//!
//! Everything here blocks: call it off the UI thread.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};

use crate::agent::AgentKind;
use crate::store::Record;

/// Untracked files past this size aren't kept (tracked ones always are).
const MAX_UNTRACKED_BYTES: u64 = 10_000_000;
/// With more untracked files than this (a dependency folder nobody ignored) no snapshot is taken.
const MAX_UNTRACKED_FILES: usize = 5_000;
/// The newest turns of a thread whose snapshots are kept.
const TURNS_KEPT: usize = 100;
/// Git's id for a file that isn't there.
const NO_FILE: &str = "000000";
const SUBMODULE: &str = "160000";

// ---------- the conversation ----------

/// Where the agent's own session stood when a turn ended.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub agent: AgentKind,
    pub account: String,
    pub session: String,
    /// The last message of the turn, for agents that can go back to one (Claude).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// What the agent knew before a message.
#[derive(Clone, Debug, PartialEq)]
pub enum Before {
    /// Nothing: it was the first message, or came right after `/clear`.
    Nothing,
    /// The session as it stood at this point.
    At(Point),
    /// A conversation the agent's session can't be taken back to; it has to be told about it.
    Told,
}

/// A conversation taken back to before one of the user's messages.
#[derive(Debug)]
pub struct Cut {
    /// The records before the message.
    pub kept: Vec<Record>,
    pub before: Before,
    pub text: String,
    /// The message's images, as file names in the thread's files folder.
    pub images: Vec<String>,
    /// The turns from the message on, oldest first.
    pub turns: Vec<String>,
}

/// Leave out what was rewound, so the conversation reads as the user left it.
pub fn effective(records: Vec<Record>) -> Vec<Record> {
    let mut kept: Vec<Record> = Vec::with_capacity(records.len());
    for record in records {
        if let Record::Rewound { prompt, .. } = &record
            && let Some(at) = start_of(&kept, *prompt)
        {
            kept.truncate(at);
            // Going back to the same place again says so once.
            while matches!(kept.last(), Some(Record::Rewound { .. })) {
                kept.pop();
            }
        }
        kept.push(record);
    }
    kept
}

/// Where message `prompt` (counted from 0) begins: its turn's start, if it began one.
fn start_of(records: &[Record], prompt: usize) -> Option<usize> {
    let at = records.iter().enumerate().filter(|(_, r)| matches!(r, Record::Prompt { .. })).nth(prompt)?.0;
    let began_turn = at > 0 && matches!(records[at - 1], Record::TurnStart { .. });
    Some(at - began_turn as usize)
}

/// Take the conversation in `records` (see [`effective`]) back to before message `prompt`.
pub fn cut(mut records: Vec<Record>, prompt: usize) -> Option<Cut> {
    let at = start_of(&records, prompt)?;
    let dropped = records.split_off(at);
    let (text, images) = dropped.iter().find_map(|r| match r {
        Record::Prompt { text, images } => Some((text.clone(), images.clone())),
        _ => None,
    })?;
    let began_turn = matches!(dropped.first(), Some(Record::TurnStart { .. }));
    // Moved out of a removed worktree since: the session and the files were in another folder.
    let moved = dropped.iter().any(|r| matches!(r, Record::AgentSwitch { from, to } if from == to));
    let turns = dropped
        .iter()
        .filter(|_| !moved)
        .filter_map(|r| match r {
            Record::TurnStart { id } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let mut before = Before::Nothing;
    for record in &records {
        match record {
            // Cleared during the turn, with nothing said after.
            Record::TurnEnd { point: Some(point) } if before == Before::Nothing && point.message.is_none() => {}
            Record::TurnEnd { point: Some(point) } => before = Before::At(point.clone()),
            Record::Event { event: crate::agent::AgentEvent::ConversationReset } => before = Before::Nothing,
            // Until the turn ends, the session isn't anywhere it can be taken back to.
            Record::Prompt { .. } | Record::AgentSwitch { .. } | Record::AccountSwitch { .. } => before = Before::Told,
            Record::Rewound { told: true, .. } => before = Before::Told,
            _ => {}
        }
    }
    // Sent while the agent worked: what it knew is in the middle of a turn.
    if (!began_turn || moved) && before != Before::Nothing {
        before = Before::Told;
    }
    Some(Cut { kept: records, before, text, images, turns })
}

/// The turns that answered message `prompt`, including any the agent started itself after it.
pub fn turns_of(records: &[Record], prompt: usize) -> Vec<String> {
    let mut turns = Vec::new();
    let mut prompts = 0;
    for (ix, record) in records.iter().enumerate() {
        match record {
            Record::Prompt { .. } => prompts += 1,
            Record::TurnStart { id } => {
                let own = matches!(records.get(ix + 1), Some(Record::Prompt { .. }));
                if prompts + own as usize == prompt + 1 {
                    turns.push(id.clone());
                }
            }
            _ => {}
        }
    }
    turns
}

// ---------- snapshots ----------

/// A new turn's id: its thread, and a part that sorts by time.
pub fn new_turn(thread: &str) -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    format!("{thread}/{ms:013x}{}", &crate::store::new_id()[..6])
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Moment {
    Start,
    End,
}

fn turn_ref(turn: &str, moment: Moment) -> String {
    format!("refs/tj/{turn}/{}", if moment == Moment::Start { "start" } else { "end" })
}

/// Git in a checkout, optionally with an index file of its own.
struct Git<'a> {
    root: &'a Path,
    index: Option<&'a Path>,
}

impl Git<'_> {
    fn run(&self, args: &[&str], input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut command = Command::new("git");
        command.arg("--literal-pathspecs").arg("-C").arg(self.root).args(args);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command.env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env("GIT_OPTIONAL_LOCKS", "0");
        match self.index {
            Some(index) => command.env("GIT_INDEX_FILE", index),
            None => command.env_remove("GIT_INDEX_FILE"),
        };
        crate::spawn_trace::record_cmd("rewind::git", &command);
        let mut child = command.spawn().context("could not run git")?;
        let mut stdin = child.stdin.take().context("git stdin")?;
        let input = input.to_vec();
        // Written on the side: a long list could fill the pipe while git fills the other one.
        let writer = std::thread::spawn(move || drop(stdin.write_all(&input)));
        let out = child.wait_with_output()?;
        let _ = writer.join();
        ensure!(
            out.status.success(),
            "Git {} failed: {}",
            args.iter().find(|a| !a.starts_with('-')).unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(out.stdout)
    }

    fn text(&self, args: &[&str]) -> anyhow::Result<String> {
        Ok(String::from_utf8(self.run(args, b"")?)?.trim_end_matches('\n').to_owned())
    }
}

/// The top folder of the checkout `dir` is in.
fn top(dir: &Path) -> anyhow::Result<PathBuf> {
    Ok(PathBuf::from(Git { root: dir, index: None }.text(&["rev-parse", "--show-toplevel"])?))
}

/// An index file of TJ's own, gone when dropped.
struct TempIndex(tempfile::TempDir);

impl TempIndex {
    fn new() -> anyhow::Result<Self> {
        Ok(Self(tempfile::Builder::new().prefix("tj-index-").tempdir()?))
    }
    fn path(&self) -> PathBuf {
        self.0.path().join("index")
    }
}

/// Keep the checkout's files as they are now under `name`.
fn keep(root: &Path, name: &str) -> anyhow::Result<()> {
    let git = Git { root, index: None };
    let index = TempIndex::new()?;
    let index_path = index.path();
    // Starting from the real index, Git only reads files that changed since it was written.
    let real = root.join(git.text(&["rev-parse", "--git-path", "index"])?);
    if real.exists() {
        let written = std::fs::metadata(&real)?.modified()?;
        std::fs::copy(&real, &index_path).context("could not copy Git's index")?;
        // Git compares it with the files' times to tell which could have changed just after.
        std::fs::File::options().append(true).open(&index_path)?.set_modified(written)?;
    }
    let own = Git { root, index: Some(&index_path) };
    own.run(&["add", "--update"], b"")?;

    let status =
        own.run(&["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all", "--ignored=matching"], b"")?;
    let (mut untracked, mut skipped) = (Vec::new(), Vec::new());
    for entry in status.split(|b| *b == 0) {
        match entry.split_at_checked(3) {
            // A nested repository is listed as a folder, and isn't this one's to keep.
            Some((b"?? ", path)) if !path.ends_with(b"/") => untracked.push(path),
            // Ignored files aren't kept either, but are known to be there: the rules can change.
            Some((b"?? " | b"!! ", path)) => {
                skipped.extend_from_slice(path);
                skipped.push(0);
            }
            _ => {}
        }
    }
    ensure!(untracked.len() <= MAX_UNTRACKED_FILES, "{} untracked files are too many to keep", untracked.len());
    let mut add = Vec::new();
    for path in untracked {
        let fits = std::fs::symlink_metadata(root.join(as_path(path))).is_ok_and(|m| m.len() <= MAX_UNTRACKED_BYTES);
        let list = if fits { &mut add } else { &mut skipped };
        list.extend_from_slice(path);
        list.push(0);
    }
    if !add.is_empty() {
        // A file that goes away meanwhile (a build's) must not lose the rest.
        own.run(&["update-index", "--add", "--remove", "-z", "--stdin"], &add)?;
    }
    let files = own.text(&["write-tree"])?;
    let skipped = String::from_utf8(git.run(&["hash-object", "-w", "--stdin"], &skipped)?)?;
    let tree = format!("040000 tree {files}\tfiles\n100644 blob {}\tskipped\n", skipped.trim());
    let tree = String::from_utf8(git.run(&["mktree"], tree.as_bytes())?)?;
    git.run(&["update-ref", name, tree.trim()], b"")?;
    Ok(())
}

fn as_path(bytes: &[u8]) -> &Path {
    use std::os::unix::ffi::OsStrExt as _;
    Path::new(std::ffi::OsStr::from_bytes(bytes))
}

/// Keep the checkout as it is at the start or end of `turn`. A folder outside Git, or one whose
/// files can't be kept, has no snapshot; going back then leaves its files alone.
pub fn snapshot(dir: &Path, turn: &str, moment: Moment) -> anyhow::Result<()> {
    let root = top(dir)?;
    keep(&root, &turn_ref(turn, moment))?;
    if moment == Moment::Start
        && let Some((thread, _)) = turn.split_once('/')
    {
        prune(&root, thread, TURNS_KEPT)?;
    }
    Ok(())
}

/// Forget all but the newest `keep` turns of `thread`. Git frees their files by itself later.
fn prune(root: &Path, thread: &str, keep: usize) -> anyhow::Result<()> {
    let git = Git { root, index: None };
    let refs = git.text(&["for-each-ref", "--format=%(refname)", &format!("refs/tj/{thread}/")])?;
    let turns: BTreeSet<&str> = refs.lines().filter_map(|r| r.rsplit_once('/')).map(|(turn, _)| turn).collect();
    let old: HashSet<&str> = turns.iter().rev().skip(keep).copied().collect();
    let gone: String = refs
        .lines()
        .filter(|r| r.rsplit_once('/').is_some_and(|(turn, _)| old.contains(turn)))
        .map(|r| format!("delete {r}\n"))
        .collect();
    if !gone.is_empty() {
        git.run(&["update-ref", "--stdin"], gone.as_bytes())?;
    }
    Ok(())
}

/// Forget a deleted thread's snapshots.
pub fn forget(dir: &Path, thread: &str) -> anyhow::Result<()> {
    prune(&top(dir)?, thread, 0)
}

// ---------- files ----------

/// A file's Git mode and content id.
type Version = (String, String);

/// The files that differ between two trees: path, then what it was and what it became.
fn differences(git: &Git, from: &str, to: &str) -> anyhow::Result<BTreeMap<Vec<u8>, (Version, Version)>> {
    let out = git.run(&["diff-tree", "-r", "-z", "--raw", "--no-abbrev", "--no-renames", from, to], b"")?;
    let mut parts = out.split(|b| *b == 0);
    let mut found = BTreeMap::new();
    while let (Some(about), Some(path)) = (parts.next(), parts.next()) {
        let about = String::from_utf8_lossy(about);
        let mut words = about.trim_start_matches(':').split(' ').map(str::to_owned);
        let (Some(old_mode), Some(new_mode), Some(old), Some(new)) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            continue;
        };
        found.insert(path.to_vec(), ((old_mode, old), (new_mode, new)));
    }
    Ok(found)
}

/// A file going back would change.
#[derive(Clone, Debug, PartialEq)]
pub struct File {
    path: Vec<u8>,
    /// It didn't exist then: going back deletes it.
    pub delete: bool,
    /// Something besides this thread's turns changed it too, or may have.
    pub shared: bool,
    /// It isn't there now.
    gone: bool,
}

impl File {
    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }
}

/// The files to change to take the checkout back to a turn's start.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    root: PathBuf,
    /// The snapshot to go back to.
    to: String,
    /// The checkout as it was when the plan was made. It's what undoes going back.
    pub undo: String,
    pub files: Vec<File>,
}

/// Work out what taking the checkout in `dir` back to before `turns` changes. `others` are
/// files other threads edited (relative to the checkout's top folder, or absolute).
pub fn plan(dir: &Path, turns: &[String], others: &HashSet<String>) -> anyhow::Result<Plan> {
    let first = turns.first().context("TJ has no snapshot from before this message.")?;
    let root = top(dir)?;
    let git = Git { root: &root, index: None };
    let has = |name: &str| git.run(&["rev-parse", "--verify", "--quiet", name], b"").is_ok();
    let to = turn_ref(first, Moment::Start);
    ensure!(has(&to), "TJ has no snapshot from before this message.");
    let thread = first.split('/').next().unwrap_or_default();
    let undo = format!("refs/tj/{}/before", new_turn(thread));
    keep(&root, &undo)?;

    // Each turn's files from start to end, then what changed between it and the next.
    let (mut moments, mut ended) = (vec![to.clone()], Vec::new());
    for (ix, turn) in turns.iter().enumerate() {
        let start = turn_ref(turn, Moment::Start);
        if ix > 0 {
            ensure!(has(&start), "TJ is missing a snapshot of a later turn.");
            moments.push(start);
        }
        let end = turn_ref(turn, Moment::End);
        // A turn TJ didn't see end lasts until the next, or until now. The user may have changed
        // files in that time too.
        moments.push(if has(&end) {
            ended.push(true);
            end
        } else {
            ended.push(false);
            turns.get(ix + 1).map_or_else(|| undo.clone(), |next| turn_ref(next, Moment::Start))
        });
    }
    moments.push(undo.clone());
    let files = |name: &str| format!("{name}:files");
    let (mut ours, mut theirs) = (BTreeSet::new(), BTreeSet::new());
    for (ix, pair) in moments.windows(2).enumerate() {
        let changed = differences(&git, &files(&pair[0]), &files(&pair[1]))?;
        if ix % 2 == 1 || !ended[ix / 2] {
            theirs.extend(changed.keys().cloned());
        }
        if ix % 2 == 0 {
            ours.extend(changed.into_keys());
        }
    }
    // A file that was there at some point but not kept isn't known to be new or gone.
    let mut unknown = HashSet::new();
    for name in &moments {
        let skipped = git.run(&["cat-file", "blob", &format!("{name}:skipped")], b"")?;
        unknown.extend(skipped.split(|b| *b == 0).map(<[u8]>::to_vec));
    }
    let unknown = |path: &[u8]| {
        unknown.contains(path) || path.iter().enumerate().any(|(ix, b)| *b == b'/' && unknown.contains(&path[..=ix]))
    };
    let others: HashSet<&Path> =
        others.iter().map(|p| Path::new(p).strip_prefix(&root).unwrap_or(Path::new(p))).collect();
    let files = differences(&git, &files(&to), &files(&undo))?
        .into_iter()
        .filter(|(path, (then, now))| {
            ours.contains(path) && !unknown(path) && then.0 != SUBMODULE && now.0 != SUBMODULE
        })
        .map(|(path, (then, now))| File {
            delete: then.0 == NO_FILE,
            gone: now.0 == NO_FILE,
            shared: theirs.contains(&path) || others.contains(as_path(&path)),
            path,
        })
        .collect();
    Ok(Plan { root, to, undo, files })
}

impl Plan {
    /// Forget the snapshot of now: nothing was changed.
    pub fn drop_undo(&self) {
        let _ = Git { root: &self.root, index: None }.run(&["update-ref", "-d", &self.undo], b"");
    }

    /// The command that puts one of the files back as it was before going back.
    pub fn undo_command(&self) -> String {
        format!("git restore --source={}:files -- <file>", self.undo)
    }

    /// Put `files` back as they were.
    pub fn restore(&self, files: &[File]) -> Result<(), NotRestored> {
        self.check(files).map_err(|error| NotRestored { error, touched: false })?;
        self.put_back(files).map_err(|error| NotRestored { error, touched: true })
    }

    /// Refuse if a file changed since the plan was made, or if something TJ has no copy of would
    /// have to go.
    fn check(&self, files: &[File]) -> anyhow::Result<()> {
        let git = Git { root: &self.root, index: None };
        let check = format!("{}-check", self.undo);
        keep(&self.root, &check)?;
        let moved = differences(&git, &format!("{}:files", self.undo), &format!("{check}:files"));
        let _ = git.run(&["update-ref", "-d", &check], b"");
        let moved = moved?;
        if let Some(file) = files.iter().find(|f| moved.contains_key(&f.path)) {
            anyhow::bail!("{} changed just now. Nothing was put back.", file.name());
        }

        let deleted: HashSet<&Path> = files.iter().filter(|f| f.delete).map(|f| as_path(&f.path)).collect();
        for file in files.iter().filter(|f| !f.delete) {
            let path = as_path(&file.path);
            let in_the_way =
                |at: &Path| anyhow::anyhow!("{} is in the way of {}. Nothing was put back.", at.display(), file.name());
            // A folder it was in may be a file now.
            for parent in path.ancestors().skip(1).filter(|p| !p.as_os_str().is_empty()) {
                let is_file = std::fs::symlink_metadata(self.root.join(parent)).is_ok_and(|m| !m.is_dir());
                ensure!(!is_file || deleted.contains(parent), in_the_way(parent));
            }
            match std::fs::symlink_metadata(self.root.join(path)) {
                Ok(there) if there.is_dir() => {
                    if let Some(kept) = other_than(&self.root, path, &deleted)? {
                        return Err(in_the_way(&kept));
                    }
                }
                Ok(_) => ensure!(!file.gone, in_the_way(path)),
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn put_back(&self, files: &[File]) -> anyhow::Result<()> {
        let mut back = Vec::new();
        for file in files.iter().filter(|f| !f.delete) {
            back.extend_from_slice(&file.path);
            back.push(0);
        }
        // Deleted first: a file may be in the way of a folder that comes back.
        for file in files.iter().filter(|f| f.delete) {
            let path = self.root.join(as_path(&file.path));
            match std::fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    return Err(err).with_context(|| format!("could not delete {}", file.name()));
                }
                _ => {}
            }
            // Folders it leaves empty go too, as Git would do.
            let mut dir = path.parent();
            while let Some(parent) = dir.filter(|d| *d != self.root && std::fs::remove_dir(d).is_ok()) {
                dir = parent.parent();
            }
        }
        if !back.is_empty() {
            let index = TempIndex::new()?;
            let index_path = index.path();
            let own = Git { root: &self.root, index: Some(&index_path) };
            own.run(&["read-tree", &format!("{}:files", self.to)], b"")?;
            own.run(&["checkout-index", "--force", "-z", "--stdin"], &back)?;
        }
        Ok(())
    }
}

/// Why files weren't put back.
#[derive(Debug)]
pub struct NotRestored {
    pub error: anyhow::Error,
    /// Some may have been: the snapshot in [`Plan::undo`] has them all.
    pub touched: bool,
}

/// Something in folder `dir` (relative to `root`) that isn't one of `files`.
fn other_than(root: &Path, dir: &Path, files: &HashSet<&Path>) -> anyhow::Result<Option<PathBuf>> {
    for entry in std::fs::read_dir(root.join(dir))? {
        let entry = entry?;
        let path = dir.join(entry.file_name());
        let other = if entry.file_type()?.is_dir() {
            other_than(root, &path, files)?
        } else {
            (!files.contains(path.as_path())).then_some(path)
        };
        if other.is_some() {
            return Ok(other);
        }
    }
    Ok(None)
}

/// The patch of what changed from the start of the first of `turns` to the end of the last.
/// A last turn still under way is compared with the files as they are now.
pub fn turn_patch(dir: &Path, turns: &[String]) -> anyhow::Result<String> {
    let (first, last) = (turns.first(), turns.last());
    let first = first.context("TJ has no snapshot from this turn.")?;
    let root = top(dir)?;
    let git = Git { root: &root, index: None };
    let has = |name: &str| git.run(&["rev-parse", "--verify", "--quiet", name], b"").is_ok();
    let start = turn_ref(first, Moment::Start);
    ensure!(has(&start), "TJ has no snapshot from this turn.");
    let end = turn_ref(last.unwrap_or(first), Moment::End);
    let now = format!("{end}-now");
    let ended = has(&end);
    if !ended {
        keep(&root, &now)?;
    }
    let to = if ended { &end } else { &now };
    let patch = git.run(
        &["diff", "--no-color", "--no-ext-diff", "-M", &format!("{start}:files"), &format!("{to}:files"), "--"],
        b"",
    );
    if !ended {
        let _ = git.run(&["update-ref", "-d", &now], b"");
    }
    Ok(String::from_utf8_lossy(&patch?).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEvent;

    struct Repo(tempfile::TempDir);

    impl Repo {
        fn new() -> Self {
            let repo = Self(tempfile::tempdir().unwrap());
            repo.git(&["init", "-q"]);
            repo.write("a.txt", "a1\n");
            repo.write("b.txt", "b1\n");
            repo.write(".gitignore", "ignored\n");
            repo.git(&["add", "-A"]);
            repo.git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "one"]);
            repo
        }
        fn dir(&self) -> &Path {
            self.0.path()
        }
        fn git(&self, args: &[&str]) -> String {
            Git { root: self.dir(), index: None }.text(args).unwrap()
        }
        fn write(&self, path: &str, text: &str) {
            let path = self.dir().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn read(&self, path: &str) -> Option<String> {
            std::fs::read_to_string(self.dir().join(path)).ok()
        }
        fn turn(&self, id: &str, work: impl FnOnce(&Self)) -> String {
            let id = format!("thread/{id}");
            snapshot(self.dir(), &id, Moment::Start).unwrap();
            work(self);
            snapshot(self.dir(), &id, Moment::End).unwrap();
            id
        }
        fn plan(&self, turns: &[String]) -> Plan {
            plan(self.dir(), turns, &HashSet::new()).unwrap()
        }
    }

    fn listed(plan: &Plan) -> Vec<(String, bool, bool)> {
        plan.files.iter().map(|f| (f.name(), f.delete, f.shared)).collect()
    }

    #[test]
    fn going_back_puts_only_this_threads_files_back() {
        let repo = Repo::new();
        repo.write("a.txt", "a, edited by the user\n");
        repo.git(&["add", "a.txt"]);
        let staged = repo.git(&["diff", "--cached"]);
        let one = repo.turn("1", |r| {
            r.write("a.txt", "a, by the agent\n");
            r.write("new dir/näw file.txt", "new\n");
            r.write("ignored", "build output\n");
        });
        repo.write("mine.txt", "the user's own\n");
        let two = repo.turn("2", |r| std::fs::remove_file(r.dir().join("b.txt")).unwrap());

        let plan = repo.plan(&[one, two]);
        let name = "new dir/näw file.txt".to_string();
        assert_eq!(
            listed(&plan),
            [("a.txt".into(), false, false), ("b.txt".into(), false, false), (name, true, false)]
        );
        plan.restore(&plan.files).unwrap();
        assert_eq!(repo.read("a.txt").unwrap(), "a, edited by the user\n", "not the committed version");
        assert_eq!(repo.read("b.txt").unwrap(), "b1\n");
        assert!(!repo.dir().join("new dir").exists(), "the folder it made goes too");
        assert_eq!(repo.read("mine.txt").unwrap(), "the user's own\n");
        assert_eq!(repo.read("ignored").unwrap(), "build output\n");
        assert_eq!(repo.git(&["diff", "--cached"]), staged, "what was staged stays staged");
        assert_eq!(repo.git(&["log", "--all", "--oneline"]).lines().count(), 1, "nothing of TJ's in the log");

        // The command the thread shows undoes it.
        repo.git(&["restore", &format!("--source={}:files", plan.undo), "--", "a.txt"]);
        assert_eq!(repo.read("a.txt").unwrap(), "a, by the agent\n");
    }

    #[test]
    fn files_someone_else_changed_are_marked() {
        let repo = Repo::new();
        let one = repo.turn("1", |r| {
            r.write("a.txt", "agent\n");
            r.write("b.txt", "agent\n");
            r.write("c.txt", "agent\n");
        });
        repo.write("a.txt", "agent, then the user\n");
        let two = repo.turn("2", |r| r.write("a.txt", "agent, the user, agent again\n"));
        let others = HashSet::from([repo.dir().canonicalize().unwrap().join("c.txt").display().to_string()]);
        let plan = plan(repo.dir(), &[one, two], &others).unwrap();
        assert_eq!(
            listed(&plan),
            [("a.txt".into(), false, true), ("b.txt".into(), false, false), ("c.txt".into(), true, true)]
        );
    }

    #[test]
    fn a_file_changed_while_deciding_stops_going_back() {
        let repo = Repo::new();
        let one = repo.turn("1", |r| {
            r.write("a.txt", "agent\n");
            r.write("b.txt", "agent\n");
        });
        let plan = repo.plan(&[one]);
        repo.write("b.txt", "saved just now\n");
        let err = plan.restore(&plan.files).unwrap_err();
        assert!(!err.touched && err.error.to_string().contains("b.txt changed just now"));
        assert_eq!(repo.read("a.txt").unwrap(), "agent\n", "nothing was touched");
        assert_eq!(repo.read("b.txt").unwrap(), "saved just now\n");
        plan.restore(&plan.files[..1]).unwrap();
        assert_eq!(repo.read("a.txt").unwrap(), "a1\n", "the others can still go back");
    }

    #[test]
    fn a_file_too_big_to_keep_is_never_deleted() {
        let repo = Repo::new();
        let big = std::fs::File::create(repo.dir().join("data.bin")).unwrap();
        big.set_len(MAX_UNTRACKED_BYTES + 1).unwrap();
        // It shrinks during the turn, so only the later snapshot has it.
        let one = repo.turn("1", |r| r.write("data.bin", "small now\n"));
        assert_eq!(listed(&repo.plan(&[one])), []);
    }

    #[test]
    fn files_that_were_or_became_ignored_are_left_alone() {
        let repo = Repo::new();
        repo.write("secret", "the user's\n");
        let one = repo.turn("1", |r| r.write(".gitignore", "ignored\nsecret\n"));
        repo.write("secret", "edited since, in no snapshot\n");
        assert_eq!(listed(&repo.plan(&[one])), [(".gitignore".into(), false, false)]);

        let repo = Repo::new();
        repo.write("ignored", "the user's\n");
        repo.write("nested/file", "a repository of its own\n");
        Git { root: &repo.dir().join("nested"), index: None }.text(&["init", "-q"]).unwrap();
        let one = repo.turn("1", |r| {
            r.write(".gitignore", "");
            std::fs::remove_dir_all(r.dir().join("nested/.git")).unwrap();
        });
        assert_eq!(listed(&repo.plan(&[one])), [(".gitignore".into(), false, false)]);

        // Ignored folders count too, and a file that comes back while deciding.
        let repo = Repo::new();
        repo.write("c.txt", "untracked\n");
        repo.write("ignored/deep/file", "the user's\n");
        let one = repo.turn("1", |r| {
            r.write(".gitignore", "");
            std::fs::remove_file(r.dir().join("c.txt")).unwrap();
        });
        let plan = repo.plan(&[one]);
        assert_eq!(listed(&plan).len(), 2);
        repo.write(".git/info/exclude", "c.txt\n");
        repo.write("c.txt", "new, and ignored\n");
        let err = plan.restore(&plan.files).unwrap_err();
        assert!(!err.touched && err.error.to_string().contains("c.txt is in the way"), "{err:?}");
        assert_eq!(repo.read("c.txt").unwrap(), "new, and ignored\n");
    }

    #[test]
    fn a_folder_in_the_way_only_goes_if_everything_in_it_does() {
        let repo = Repo::new();
        let one = repo.turn("1", |r| {
            std::fs::remove_file(r.dir().join("a.txt")).unwrap();
            r.write("a.txt/new", "agent\n");
        });
        let plan = repo.plan(&[one]);
        repo.write("a.txt/ignored", "the user's\n");
        let err = plan.restore(&plan.files).unwrap_err();
        assert!(!err.touched && err.error.to_string().contains("a.txt/ignored is in the way"), "{err:?}");
        assert!(repo.read("a.txt/new").is_some(), "nothing was touched");
        std::fs::remove_file(repo.dir().join("a.txt/ignored")).unwrap();
        let back: Vec<File> = plan.files.iter().filter(|f| !f.delete).cloned().collect();
        assert!(!plan.restore(&back).unwrap_err().touched, "the file in it isn't picked");
        plan.restore(&plan.files).unwrap();
        assert_eq!(repo.read("a.txt").unwrap(), "a1\n");

        // The other way around: a file where its folder was.
        let repo = Repo::new();
        repo.write("dir/x", "x\n");
        let one = repo.turn("1", |r| {
            std::fs::remove_dir_all(r.dir().join("dir")).unwrap();
            r.write("dir", "agent\n");
        });
        let plan = repo.plan(&[one]);
        let back: Vec<File> = plan.files.iter().filter(|f| !f.delete).cloned().collect();
        assert!(!plan.restore(&back).unwrap_err().touched);
        plan.restore(&plan.files).unwrap();
        assert_eq!(repo.read("dir/x").unwrap(), "x\n");
    }

    #[test]
    fn a_turn_cut_short_lasts_until_now() {
        let repo = Repo::new();
        let one = "thread/1".to_string();
        snapshot(repo.dir(), &one, Moment::Start).unwrap();
        repo.write("a.txt", "half done\n");
        assert!(turn_patch(repo.dir(), std::slice::from_ref(&one)).unwrap().contains("+half done"));
        let plan = repo.plan(&[one]);
        assert_eq!(listed(&plan), [("a.txt".into(), false, true)], "the user may have changed it since");
        plan.drop_undo();
        assert_eq!(repo.git(&["for-each-ref", "--format=%(refname)", "refs/tj"]), "refs/tj/thread/1/start");
    }

    #[test]
    fn a_repository_with_nothing_committed_works_too() {
        let dir = tempfile::tempdir().unwrap();
        Git { root: dir.path(), index: None }.text(&["init", "-q"]).unwrap();
        snapshot(dir.path(), "thread/1", Moment::Start).unwrap();
        std::fs::write(dir.path().join("a.txt"), "new\n").unwrap();
        let plan = plan(dir.path(), &["thread/1".into()], &HashSet::new()).unwrap();
        assert_eq!(listed(&plan), [("a.txt".into(), true, true)]);
    }

    #[test]
    fn a_turns_patch_leaves_out_what_came_before_and_after() {
        let repo = Repo::new();
        repo.write("b.txt", "before\n");
        let one = repo.turn("1", |r| r.write("a.txt", "during\n"));
        repo.write("a.txt", "after\n");
        let patch = turn_patch(repo.dir(), &[one]).unwrap();
        assert!(patch.contains("+during") && !patch.contains("before") && !patch.contains("after"), "{patch}");
    }

    #[test]
    fn a_project_in_a_subfolder_or_with_unfinished_merges_is_kept_whole() {
        let repo = Repo::new();
        repo.write("sub/x.txt", "x\n");
        snapshot(&repo.dir().join("sub"), "thread/1", Moment::Start).unwrap();
        repo.write("a.txt", "up here\n");
        repo.write("sub/x.txt", "changed\n");
        let plan = plan(&repo.dir().join("sub"), &["thread/1".into()], &HashSet::new()).unwrap();
        assert_eq!(listed(&plan).len(), 2);
        plan.restore(&plan.files).unwrap();
        assert_eq!(repo.read("sub/x.txt").unwrap(), "x\n");
        assert_eq!(repo.read("a.txt").unwrap(), "a1\n");
    }

    #[test]
    fn old_turns_and_deleted_threads_are_forgotten() {
        let repo = Repo::new();
        for id in ["1", "2", "3"] {
            repo.turn(id, |_| {});
        }
        snapshot(repo.dir(), "other/1", Moment::Start).unwrap();
        let refs = || repo.git(&["for-each-ref", "--format=%(refname)", "refs/tj"]).lines().count();
        prune(&top(repo.dir()).unwrap(), "thread", 2).unwrap();
        assert_eq!(refs(), 5);
        forget(repo.dir(), "thread").unwrap();
        assert_eq!(refs(), 1);
        assert!(plan(repo.dir(), &["thread/3".into()], &HashSet::new()).is_err());
        assert!(snapshot(tempfile::tempdir().unwrap().path(), "t/1", Moment::Start).is_err(), "outside Git");
    }

    fn prompt(text: &str) -> Record {
        Record::Prompt { text: text.into(), images: vec![] }
    }
    fn start(id: &str) -> Record {
        Record::TurnStart { id: id.into() }
    }
    fn point(message: &str) -> Point {
        Point { agent: AgentKind::Claude, account: "me".into(), session: "s".into(), message: Some(message.into()) }
    }
    fn end(message: &str) -> Record {
        Record::TurnEnd { point: Some(point(message)) }
    }

    #[test]
    fn a_cut_knows_what_the_agent_knew() {
        // One: a turn; two joins it half way; the agent works on by itself; three; cleared; four.
        let records = vec![
            start("t1"),
            prompt("one"),
            prompt("two"),
            end("m1"),
            start("t2"),
            end("m2"),
            start("t3"),
            prompt("three"),
            end("m3"),
            Record::Event { event: AgentEvent::ConversationReset },
            start("t4"),
            prompt("four"),
        ];
        let at = |n| cut(records.clone(), n).unwrap();
        assert_eq!(at(0).before, Before::Nothing);
        assert_eq!((at(0).kept.len(), at(0).turns.len()), (0, 4));
        assert_eq!(at(1).before, Before::Told, "the middle of a turn is no place to go back to");
        assert_eq!(at(2).before, Before::At(point("m2")));
        assert_eq!((at(2).text.as_str(), at(2).turns), ("three", vec!["t3".to_string(), "t4".into()]));
        assert_eq!(at(3).before, Before::Nothing, "cleared just before");
        assert!(cut(records.clone(), 4).is_none());

        assert_eq!(turns_of(&records, 1), ["t2"]);
        assert_eq!(turns_of(&records, 0), ["t1"]);
        assert_eq!(turns_of(&records, 2), ["t3"]);
    }

    #[test]
    fn a_cut_knows_of_a_clear_within_a_turn_and_of_a_move() {
        let cleared = |message: Option<&str>| {
            let point = Point { message: message.map(Into::into), ..point("") };
            vec![
                start("t1"),
                prompt("/clear"),
                Record::Event { event: AgentEvent::ConversationReset },
                Record::TurnEnd { point: Some(point) },
                start("t2"),
                prompt("two"),
            ]
        };
        assert_eq!(cut(cleared(None), 1).unwrap().before, Before::Nothing);
        assert_eq!(cut(cleared(Some("m")), 1).unwrap().before, Before::At(point("m")), "it said something after");

        let moved = Record::AgentSwitch { from: AgentKind::Claude, to: AgentKind::Claude };
        let records = vec![start("t1"), prompt("one"), end("m1"), start("t2"), prompt("two"), end("m2"), moved];
        let cut = cut(records, 1).unwrap();
        assert_eq!((cut.before, cut.turns.len()), (Before::Told, 0), "that session and those files are gone");
    }

    #[test]
    fn what_was_rewound_is_left_out_even_twice() {
        let back = |prompt, told| Record::Rewound { prompt, told, cost_usd: 1., note: "back".into() };
        let records = vec![
            start("t1"),
            prompt("one"),
            end("m1"),
            start("t2"),
            prompt("two"),
            back(1, false),
            start("t3"),
            prompt("two again"),
            end("m3"),
            back(1, true),
        ];
        let kept = effective(records);
        assert_eq!(kept, [start("t1"), prompt("one"), end("m1"), back(1, true)]);
        let mut more = kept;
        more.extend([start("t4"), prompt("two, once more")]);
        assert_eq!(cut(more, 1).unwrap().before, Before::Told, "no turn since the session was lost");
    }
}

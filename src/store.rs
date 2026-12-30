//! What TJ keeps on disk: accounts, projects and their threads, and each thread's transcript.
//!
//! - `$XDG_CONFIG_HOME/tj/accounts.toml`: the Claude accounts. Hand-editable; created on
//!   first run from the config directories found in the home folder.
//! - `$XDG_DATA_HOME/tj/projects/<project id>.json`: one file per project, with its settings
//!   and its list of threads.
//! - `$XDG_DATA_HOME/tj/local/<host name>.json`: what belongs to this machine only.
//! - `$XDG_DATA_HOME/tj/threads/<id>.jsonl`: one transcript per thread, replayed on open.
//! - `$XDG_DATA_HOME/tj/project-images/`: copies of the pictures chosen for projects.
//!
//! Set `TJ_HOME` to keep all of it in one folder instead (tests and trial runs).
//!
//! # Syncing the data folder between machines
//!
//! The data folder can be shared between machines (with Syncthing, say), each running its own
//! TJ, at the same time if need be. Home folders are assumed to be at the same place on each, so
//! a project's path means the same everywhere. Nothing is kept in one file every machine
//! rewrites:
//!
//! - **Synced, one file per project** (`projects/<id>.json`): what the project *is*: its name,
//!   folder, picture, account, agent, model and effort, permission mode, GitHub choices, and its
//!   threads with their titles, sessions and marks. A machine writes a project's file only when
//!   that project changed, in one step (a temporary file renamed over it).
//! - **Machine-local** (`local/<host name>.json`): how *this* machine shows things: the selected
//!   thread, the folded sidebar and status column, the sidebar's project order (it follows what
//!   was used last *here*), the models a running agent offered, reminders (they turn into this
//!   machine's notifications), and each project's open tabs (`area`: they hold terminal
//!   folders and are about this screen). The file is named after the host, so even when the
//!   whole folder is synced each machine reads only its own.
//!
//! Each project file is watched ([`State::rescan`]). When another machine's copy arrives it is
//! merged into this machine's rather than replacing it ([`merge_project`]): threads are united
//! by id, the one touched last winning where both have it, and the settings changed last win.
//! Deleted threads are remembered in the file (`deleted_threads`), so a copy that still has one
//! doesn't bring it back. A Syncthing conflict copy (`<id>.sync-conflict-<date>-<time>-<device>.json`)
//! is merged into its project the same way and then deleted.
//!
//! A project file deleted while TJ runs means the project was removed on another machine: it
//! is removed here too (its views close; its transcripts and notes are left to the sync), and
//! never written back. A project whose folder isn't on this machine is kept, file untouched,
//! but hidden from the sidebar ([`State::hidden`]) until the folder turns up.
//!
//! The single `state.json` of earlier versions is merged into this layout at start and then
//! renamed to `state.json.migrated-<unix time>`; it is never deleted.
//!
//! Ecosystems (`ecosystems/<id>.json`, [`crate::ecosystem`]) are shared too, one file each.
//!
//! Token use by day (`usage-history/<host name>.json`, [`crate::usage_history`]) comes from this
//! machine's session logs, so it's this machine's own too.
//!
//! Transcripts (`threads/`) and notes (`notes/<project id>.json`, reloaded when they change:
//! [`crate::notes::NotesStore`]) are already one file per id. A notes file's `.lock` beside it
//! is this machine's, as are TJ's `*.tmp` files mid-write: a Syncthing `.stignore` can leave
//! out `*.lock` and `*.tmp`.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::agent::{AgentEvent, AgentKind, PermissionMode};
use crate::attention::{Attention, Reminder};

/// Where TJ's files live.
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Self {
        if let Some(home) = std::env::var_os("TJ_HOME") {
            let home = PathBuf::from(home);
            return Self { config_dir: home.join("config"), data_dir: home.join("data") };
        }
        let home = home_dir();
        let xdg = |var: &str, fallback: &str| {
            std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(fallback))
        };
        Self {
            config_dir: xdg("XDG_CONFIG_HOME", ".config").join("tj"),
            data_dir: xdg("XDG_DATA_HOME", ".local/share").join("tj"),
        }
    }

    pub fn in_dir(dir: &Path) -> Self {
        Self { config_dir: dir.join("config"), data_dir: dir.join("data") }
    }

    pub fn accounts_file(&self) -> PathBuf {
        self.config_dir.join("accounts.toml")
    }
    /// The single state file of earlier versions, merged into `projects/` and `local/` at start.
    pub fn state_file(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }
    /// One file per project, shared between machines.
    pub fn projects_dir(&self) -> PathBuf {
        self.data_dir.join("projects")
    }
    pub fn project_file(&self, project_id: &str) -> PathBuf {
        self.projects_dir().join(format!("{project_id}.json"))
    }
    /// What belongs to this machine only, named after it.
    pub fn local_file(&self) -> PathBuf {
        self.data_dir.join("local").join(format!("{}.json", machine_name()))
    }
    /// The accounts' last usage and the models' context windows.
    pub fn usage_file(&self) -> PathBuf {
        self.data_dir.join("usage.json")
    }
    /// This machine's token use by day, read from its agents' session logs.
    pub fn usage_history_file(&self) -> PathBuf {
        self.data_dir.join("usage-history").join(format!("{}.json", machine_name()))
    }
    pub fn transcript(&self, thread_id: &str) -> PathBuf {
        self.data_dir.join("threads").join(format!("{thread_id}.jsonl"))
    }

    /// Where copies of the pictures chosen for projects are kept.
    pub fn project_images_dir(&self) -> PathBuf {
        self.data_dir.join("project-images")
    }

    /// Delete what TJ keeps for a thread: its transcript and attached images.
    pub fn delete_thread_files(&self, thread_id: &str) {
        let transcript = self.transcript(thread_id);
        let _ = fs::remove_file(&transcript);
        let _ = fs::remove_dir_all(crate::composer::files_dir(&transcript));
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// This machine's host name, made safe for a file name; "local" when it can't be found.
fn machine_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let name = fs::read_to_string("/proc/sys/kernel/hostname")
            .or_else(|_| fs::read_to_string("/etc/hostname"))
            .ok()
            .or_else(|| std::env::var("HOSTNAME").ok())
            .unwrap_or_default();
        let name: String = name
            .trim()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        if name.is_empty() { "local".to_string() } else { name }
    })
}

/// `~/x` -> `/home/me/x`.
pub fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_path_buf(),
        None => PathBuf::from(path),
    }
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

// ---------- accounts ----------

/// A Claude login, identified by its config directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    /// `CLAUDE_CONFIG_DIR`; Claude's own default (`~/.claude`) when absent. `~/` is allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    /// The expected login identity for this account, verified before Claude runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<crate::accounts::AccountIdentity>,
}

impl Account {
    pub fn config_path(&self, home: &Path) -> Option<PathBuf> {
        self.config_dir.as_deref().map(|dir| expand_tilde(dir, home))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Accounts {
    /// The account used when neither the thread nor its project names one.
    pub default: String,
    #[serde(rename = "account")]
    pub accounts: Vec<Account>,
}

impl Accounts {
    pub fn get(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    /// The thread's own choice, else the project's, else the global default; unknown ids fall through.
    pub fn resolve(&self, thread: Option<&str>, project: Option<&str>) -> &Account {
        [thread, project, Some(self.default.as_str())]
            .into_iter()
            .flatten()
            .find_map(|id| self.get(id))
            .or(self.accounts.first())
            .expect("accounts are never empty")
    }

    /// One account per Claude config directory in `home`: `~/.claude` ("Default") plus any
    /// `~/.claude-<name>` or `~/.claude_<name>` that holds a login.
    pub fn detect(home: &Path) -> Self {
        let mut extra: Vec<Account> = fs::read_dir(home)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                let suffix = name.strip_prefix(".claude-").or_else(|| name.strip_prefix(".claude_"))?.to_string();
                let dir = entry.path();
                let has_login = dir.join(".credentials.json").exists() || dir.join(".claude.json").exists();
                (dir.is_dir() && has_login && !suffix.is_empty()).then(|| Account {
                    id: suffix.to_lowercase(),
                    name: capitalize(&suffix),
                    config_dir: Some(format!("~/{name}")),
                    expected: None,
                })
            })
            .collect();
        extra.sort_by(|a, b| a.id.cmp(&b.id));
        let mut accounts =
            vec![Account { id: "default".into(), name: "Default".into(), config_dir: None, expected: None }];
        accounts.extend(extra.into_iter().filter(|a| a.id != "default"));
        Self { default: accounts[0].id.clone(), accounts }
    }

    /// Build a unique slug id from a human display name.
    pub fn unique_id(&self, name: &str) -> String {
        let mut base: String =
            name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
        while base.contains("--") {
            base = base.replace("--", "-");
        }
        let base = base.trim_matches('-').to_string();
        let base = if base.is_empty() { "account".to_string() } else { base };
        if self.get(&base).is_none() {
            return base;
        }
        (2..).map(|n| format!("{base}-{n}")).find(|id| self.get(id).is_none()).unwrap()
    }

    /// Write the full `accounts.toml` atomically.
    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        fs::create_dir_all(&paths.config_dir)?;
        let file = paths.accounts_file();
        let tmp = file.with_extension("toml.tmp");
        let body = toml::to_string_pretty(self)?;
        fs::write(
            &tmp,
            format!(
                "# TJ's Claude accounts. Each config_dir is a CLAUDE_CONFIG_DIR; leave it out for ~/.claude.\n\
                 # Log in to one with: CLAUDE_CONFIG_DIR=<dir> claude auth login\n\n{body}"
            ),
        )?;
        fs::rename(&tmp, &file)?;
        Ok(())
    }

    /// Read `accounts.toml`, creating it from [`Accounts::detect`] the first time.
    pub fn load_or_create(paths: &Paths, home: &Path) -> anyhow::Result<Self> {
        let file = paths.accounts_file();
        if file.exists() {
            let text = fs::read_to_string(&file)?;
            let accounts: Self = toml::from_str(&text).with_context(|| format!("reading {}", file.display()))?;
            anyhow::ensure!(!accounts.accounts.is_empty(), "{} lists no accounts", file.display());
            return Ok(accounts);
        }
        let accounts = Self::detect(home);
        accounts.save(paths)?;
        Ok(accounts)
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

// ---------- projects and threads ----------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThreadMeta {
    pub id: String,
    pub title: Option<String>,
    /// Unix seconds.
    pub created_at: u64,
    pub updated_at: u64,
    /// The Claude conversation to resume. It belongs to `session_account`'s config directory.
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub session_account: Option<String>,
    /// The message in `session_id` to go on from, in a session of its own (a rewind or a fork).
    /// Gone once that session exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at: Option<String>,
    /// The thread's own account, overriding the project's (a temporary switch).
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default, with = "mode_name")]
    pub mode: Option<PermissionMode>,
    /// The thread's own model and effort, overriding the project's.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The agent running the thread; threads saved before TJ knew other agents are Claude's.
    #[serde(default)]
    pub agent: AgentKind,
    /// Saved before contacting the new agent. Keep until its first successful turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_from: Option<AgentKind>,
    /// Hidden from the sidebar's list (shown under "Archived").
    #[serde(default, skip_serializing_if = "is_false")]
    pub archived: bool,
    /// The title was given by the user, so the overview doesn't replace it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub named: bool,
    /// The agent asked something or finished while the user wasn't looking, and the thread
    /// hasn't been looked at since: the sidebar marks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unseen: Option<Attention>,
}

fn is_false(b: &bool) -> bool {
    !b
}

/// Number of recent sessions on the start screen.
pub const RECENT_THREADS: usize = 5;

/// Leave the current composer out of its own list.
pub fn recent_threads<'a>(
    threads: &'a [ThreadMeta],
    current: Option<&str>,
) -> (Vec<&'a ThreadMeta>, Vec<&'a ThreadMeta>) {
    let mut sessions: Vec<_> = threads.iter().filter(|t| !t.archived && Some(t.id.as_str()) != current).collect();
    sessions.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
    let older = sessions.split_off(sessions.len().min(RECENT_THREADS));
    (sessions, older)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// The project's default account; the global default when absent.
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default, with = "mode_name")]
    pub mode: Option<PermissionMode>,
    /// The model and effort new threads start with; Claude Code's defaults when absent.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The agent new threads start with; Claude when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    #[serde(default)]
    pub threads: Vec<ThreadMeta>,
    /// The project's tabs and each one's panes (the agent, terminals, the review, GitHub).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<AreaLayout>,
    /// The layout from before each tab held its own splits; read once, then saved as `area`.
    #[serde(default, skip_serializing)]
    pub layout: Option<PaneLayout>,
    /// The project's picture; when absent, an icon found in the project, else its initials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ProjectImage>,
    /// The GitHub account (a `gh` login) for the GitHub tab; picked from the remote when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_account: Option<String>,
    /// The merge method last picked in the GitHub tab, which its merge button starts on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_merge_method: Option<crate::github::MergeMethod>,
    /// After merging in the GitHub tab, switch to the base branch, pull it, and delete the
    /// pull request's local branch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub github_pull_after_merge: bool,
    /// When the settings above last changed (Unix seconds; 0 for never, or before this was kept),
    /// so the newer settings win when another machine's copy of the project is merged in. Set
    /// when the project is saved.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub settings_at: u64,
    /// The threads deleted from the project, so another machine's copy that still lists one
    /// doesn't bring it back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_threads: Vec<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The picture chosen for a project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectImage {
    /// Its initials, even if the project has an icon.
    Initials,
    /// An image file the user picked, copied into [`Paths::project_images_dir`].
    File { path: PathBuf },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDirection {
    /// Side by side; the new pane goes on the right.
    Right,
    /// Stacked; the new pane goes below.
    Down,
}

/// One saved tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TabState {
    /// The project's agent tab; it shows whichever thread is picked in the sidebar.
    Agent,
    /// A conversation tab from before there was one agent tab per project; read as the agent tab.
    Thread { id: String },
    /// A shell, by its working directory.
    Terminal { cwd: PathBuf },
    /// The review of the project's changes.
    Review,
    /// The project's pull requests and branches on GitHub.
    #[serde(rename = "github")]
    GitHub,
    /// The project's notes.
    Notes,
    /// The page of the project's ecosystem.
    Ecosystem,
    /// A kind of tab this build doesn't know, saved by an older or newer one; left out when the
    /// layout is restored, so one stray tab can't make the whole state file unreadable.
    #[serde(other)]
    Unknown,
}

/// A saved main area: the tabs along the top bar, and which one is on show.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AreaLayout {
    pub tabs: Vec<SplitLayout>,
    pub active: usize,
}

/// One saved tab: its panes, each showing one thing, split right or down.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitLayout {
    Pane {
        view: TabState,
    },
    Split {
        direction: SplitDirection,
        /// The first side's share, 0.15 to 0.85.
        ratio: f32,
        first: Box<SplitLayout>,
        second: Box<SplitLayout>,
    },
}

impl Project {
    /// The saved area, reading the older layout if that's all there is.
    pub fn area_layout(&self) -> Option<AreaLayout> {
        self.area.clone().or_else(|| self.layout.as_ref().map(PaneLayout::to_area))
    }
}

/// The layout saved before each tab held its own splits: panes of tabs, split right or down.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneLayout {
    Pane {
        tabs: Vec<TabState>,
        active: usize,
    },
    Split {
        direction: SplitDirection,
        /// The first pane's share, 0.15 to 0.85.
        ratio: f32,
        first: Box<PaneLayout>,
        second: Box<PaneLayout>,
    },
}

impl PaneLayout {
    /// The panes as they looked, each showing the tab it had on show, become the first tab;
    /// every tab that was behind another becomes a tab of its own.
    pub fn to_area(&self) -> AreaLayout {
        let mut behind = Vec::new();
        let shown = self.shown(&mut behind);
        let tabs = shown.into_iter().chain(behind.into_iter().map(|view| SplitLayout::Pane { view })).collect();
        AreaLayout { tabs, active: 0 }
    }

    fn shown(&self, behind: &mut Vec<TabState>) -> Option<SplitLayout> {
        match self {
            PaneLayout::Pane { tabs, active } => {
                let active = (*active).min(tabs.len().saturating_sub(1));
                behind.extend(tabs.iter().enumerate().filter(|(ix, _)| *ix != active).map(|(_, t)| t.clone()));
                tabs.get(active).map(|view| SplitLayout::Pane { view: view.clone() })
            }
            PaneLayout::Split { direction, ratio, first, second } => {
                match (first.shown(behind), second.shown(behind)) {
                    (Some(first), Some(second)) => Some(SplitLayout::Split {
                        direction: *direction,
                        ratio: *ratio,
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        }
    }
}

/// Everything TJ shows: the projects with their threads, and how this machine shows them. Kept
/// as one file per project plus this machine's own file (see the module's notes); serialized
/// whole, it is the single `state.json` of earlier versions, which is still read to migrate it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The projects in the sidebar, in its order.
    pub projects: Vec<Project>,
    #[serde(default)]
    pub selected_thread: Option<String>,
    /// The sidebar is folded away (Ctrl+Shift+S, or the button at the left of the top bar).
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// The threads open in the sidebar, the latest activity first. `None` until the sidebar first fills it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_threads: Option<Vec<String>>,
    /// The projects and ecosystems pinned to the sidebar, in its order: a project's id, or
    /// `ecosystem:` and the ecosystem's. `None` until the sidebar first fills it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<Vec<String>>,
    /// The status column at the right hidden by hand (`Some(false)`); `None` (or legacy
    /// `Some(true)`) shows it whenever the window is wide enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_choice: Option<bool>,
    /// Notifications to show again later (picked on a notification).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reminders: Vec<Reminder>,
    /// The models each agent that lists them only in a running session offered last
    /// (Antigravity), so a new thread's model menu has them before its first message.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub agent_models: HashMap<AgentKind, Vec<crate::agent::ModelChoice>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub councils: BTreeMap<String, Vec<crate::helper::Choice>>,
    /// Shell commands are local to this machine, never imported from synced project files.
    #[serde(skip)]
    pub commands: BTreeMap<String, crate::delivery::Commands>,
    /// The pull requests threads watch, by thread. Local too, so only one machine acts on them.
    #[serde(skip)]
    pub watches: BTreeMap<String, crate::watch::Watch>,
    /// When each thread last edited each file, in Unix milliseconds, until the edit is committed.
    /// Files are this machine's.
    #[serde(skip)]
    pub edits: Edits,
    /// Projects whose folder isn't on this machine (another machine's, or on a drive not
    /// mounted): kept with their threads, their files left as they are, but not in the sidebar
    /// until the folder turns up ([`State::show_found`]).
    #[serde(skip)]
    pub hidden: Vec<Project>,
    #[serde(skip)]
    disk: OnDisk,
}

/// By file, then by thread: when it was last edited.
pub type Edits = BTreeMap<PathBuf, BTreeMap<String, u64>>;

/// What this machine last read or wrote, to tell what changed here from what changed on disk.
#[derive(Clone, Debug, Default)]
struct OnDisk {
    /// Each project's file, as last read or written here.
    projects: HashMap<String, Project>,
    /// Each project file's stamp when last read or written, so a rescan reads only files that
    /// were written since.
    stamps: HashMap<String, Stamp>,
    /// This machine's file, as last read or written.
    local: Option<LocalFile>,
    /// What went wrong reading or writing, for the window to show.
    problems: Vec<String>,
}

/// Bookkeeping, not part of what the state is.
impl PartialEq for OnDisk {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A file's modification time, size and inode: a change in any means it was written again.
type Stamp = (std::time::SystemTime, u64, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

/// This machine's own file: how it shows the projects, which other machines don't share.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct LocalFile {
    /// The sidebar's projects, by id, in order. Projects not in it go at the end.
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    selected_thread: Option<String>,
    #[serde(default)]
    sidebar_collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_threads: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pinned: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status_choice: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reminders: Vec<Reminder>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    agent_models: HashMap<AgentKind, Vec<crate::agent::ModelChoice>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    councils: BTreeMap<String, Vec<crate::helper::Choice>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    commands: BTreeMap<String, crate::delivery::Commands>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    watches: BTreeMap<String, crate::watch::Watch>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    edits: Edits,
    /// Each project's tabs, by project id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    areas: BTreeMap<String, AreaLayout>,
}

/// What a [`State::rescan`] changed.
#[derive(Debug, Default)]
pub struct Rescan {
    /// Projects or threads changed, came or went: the sidebar may look different.
    pub changed: bool,
    /// Projects whose file was deleted (removed on another machine), now forgotten here.
    pub removed: Vec<Project>,
}

/// What a file in `projects/` is.
#[derive(Debug, PartialEq)]
enum ProjectEntry {
    /// `<id>.json`: the project's file.
    File(String),
    /// `<id>.sync-conflict-<date>-<time>-<device>.json`: Syncthing's copy of a version that lost
    /// a conflict, to be merged into the project's file.
    Conflict(String),
}

fn project_entry(name: &str) -> Option<ProjectEntry> {
    // Syncthing's temporary files start with a dot; TJ's own end in `.tmp`.
    if name.starts_with('.') {
        return None;
    }
    let stem = name.strip_suffix(".json")?;
    match stem.split_once(".sync-conflict-") {
        Some((id, _)) if !id.is_empty() && !id.contains('.') => Some(ProjectEntry::Conflict(id.to_string())),
        Some(_) => None,
        None if !stem.is_empty() && !stem.contains('.') => Some(ProjectEntry::File(stem.to_string())),
        None => None,
    }
}

/// The files in `projects/` by name, or `None` when the folder can't be read.
fn list_projects(dir: &Path) -> Option<Vec<(ProjectEntry, PathBuf)>> {
    let mut found: Vec<(String, ProjectEntry, PathBuf)> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            project_entry(&name).map(|kind| (name, kind, entry.path()))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Some(found.into_iter().map(|(_, kind, path)| (kind, path)).collect())
}

/// Read a project file. The id is the file's: a copy saved under another name can't pose as a
/// second project with the same id.
fn read_project(path: &Path, id: &str) -> anyhow::Result<Project> {
    let text = fs::read_to_string(path)?;
    let mut project: Project = serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
    project.id = id.to_string();
    project.area = None;
    project.layout = None;
    Ok(project)
}

/// Write a file in one step: a crash, or a sync mid-save, never leaves half of it.
fn write_json(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// `file` renamed beside itself to `<name>.<label>-<unix time>`, never onto an earlier one (from
/// a restart in the same second). Where it went, or `None` if it couldn't be moved.
fn move_beside(file: &Path, label: &str) -> Option<PathBuf> {
    let name = file.file_name()?.to_string_lossy().to_string();
    let stamp = now();
    let kept = (0..)
        .map(|n| match n {
            0 => file.with_file_name(format!("{name}.{label}-{stamp}")),
            n => file.with_file_name(format!("{name}.{label}-{stamp}-{n}")),
        })
        .find(|p| !p.exists())?;
    fs::rename(file, &kept).ok()?;
    Some(kept)
}

/// Whether two copies of a project have the same settings (all but its threads).
fn same_settings(a: &Project, b: &Project) -> bool {
    // Spelled out in full, so a new field can't be left out of the comparison unnoticed.
    let Project {
        id: _,
        name,
        path,
        account,
        mode,
        model,
        effort,
        agent,
        threads: _,
        area: _,
        layout: _,
        image,
        github_account,
        github_merge_method,
        github_pull_after_merge,
        settings_at: _,
        deleted_threads: _,
    } = a;
    (name, path, account, mode, model, effort, agent, image, github_account, github_merge_method)
        == (
            &b.name,
            &b.path,
            &b.account,
            &b.mode,
            &b.model,
            &b.effort,
            &b.agent,
            &b.image,
            &b.github_account,
            &b.github_merge_method,
        )
        && *github_pull_after_merge == b.github_pull_after_merge
}

/// Merge another machine's copy of a project (`theirs`) into this machine's (`ours`). `base` is
/// the project's file as this machine last read or wrote it, which tells which side changed
/// what; there is none for a Syncthing conflict copy or an earlier version's `state.json`.
///
/// - Threads are united by id, less those either side deleted. A thread both have is the copy
///   touched last (`updated_at`); on a tie (a rename or an archive doesn't touch it), theirs if
///   ours is as it was in `base`, else ours. Threads that came from theirs, or moved up there,
///   are placed among ours by when they were touched; ours keep their order.
/// - The settings are the side's that changed them last (`settings_at`); on a tie, theirs if
///   ours are as they were in `base`.
/// - The machine-local parts (`area`) are always ours.
pub fn merge_project(ours: &mut Project, base: Option<&Project>, theirs: &Project) {
    for id in &theirs.deleted_threads {
        if !ours.deleted_threads.contains(id) {
            ours.deleted_threads.push(id.clone());
        }
    }

    let ours_changed = base.is_none_or(|base| !same_settings(ours, base));
    let ours_at = match base {
        // Changed here since the last save: newer than anything saved.
        Some(base) if ours_changed => ours.settings_at.max(now()).max(base.settings_at + 1),
        _ => ours.settings_at,
    };
    let take_theirs = theirs.settings_at > ours_at || (theirs.settings_at == ours_at && !ours_changed);
    if take_theirs && !same_settings(ours, theirs) {
        let mut next = Project { threads: Vec::new(), deleted_threads: Vec::new(), ..theirs.clone() };
        next.threads = std::mem::take(&mut ours.threads);
        next.deleted_threads = std::mem::take(&mut ours.deleted_threads);
        next.id = ours.id.clone();
        next.area = ours.area.take();
        next.layout = ours.layout.take();
        *ours = next;
    } else if take_theirs {
        ours.settings_at = ours.settings_at.max(theirs.settings_at);
    }

    let deleted: HashSet<String> = ours.deleted_threads.iter().cloned().collect();
    let base_thread = |id: &str| base.and_then(|b| b.threads.iter().find(|t| t.id == id));
    let mut merged: Vec<ThreadMeta> = Vec::with_capacity(ours.threads.len());
    let mut moved: Vec<ThreadMeta> = Vec::new();
    for thread in std::mem::take(&mut ours.threads) {
        if deleted.contains(&thread.id) {
            continue;
        }
        match theirs.threads.iter().find(|t| t.id == thread.id) {
            Some(their) if their != &thread && their.updated_at > thread.updated_at => moved.push(their.clone()),
            Some(their)
                if their != &thread
                    && their.updated_at == thread.updated_at
                    && base_thread(&thread.id) == Some(&thread) =>
            {
                merged.push(their.clone())
            }
            _ => merged.push(thread),
        }
    }
    let known: HashSet<String> = merged.iter().chain(&moved).map(|t| t.id.clone()).collect();
    moved.extend(theirs.threads.iter().filter(|t| !known.contains(&t.id) && !deleted.contains(&t.id)).cloned());
    for thread in moved {
        let at = merged.iter().position(|t| t.updated_at < thread.updated_at).unwrap_or(merged.len());
        merged.insert(at, thread);
    }
    ours.threads = merged;
}

/// The default display name for a project folder (its final path segment, or the full path).
pub fn default_project_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string())
}

impl State {
    /// Read the projects and this machine's file, after merging in a `state.json` left by an
    /// earlier version (renamed `state.json.migrated-<unix time>` once its contents are
    /// written in the new layout). Projects whose folder isn't on this machine are hidden, and
    /// Syncthing conflict copies merged. Fails only on a `state.json` that can't be read: the
    /// caller sets it aside ([`State::set_aside`]) and loads again.
    pub fn load(paths: &Paths) -> anyhow::Result<Self> {
        let legacy_file = paths.state_file();
        let legacy: Option<State> = match fs::read_to_string(&legacy_file) {
            Ok(text) => {
                Some(serde_json::from_str(&text).with_context(|| format!("reading {}", legacy_file.display()))?)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err).with_context(|| format!("reading {}", legacy_file.display())),
        };

        let mut state = Self::default();
        state.read_project_files(paths);
        let local_path = paths.local_file();
        let local = match fs::read_to_string(&local_path) {
            Ok(text) => match serde_json::from_str::<LocalFile>(&text) {
                Ok(local) => Some(local),
                Err(err) => {
                    // Only how this machine shows things: start that afresh, keeping the file.
                    let kept = move_beside(&local_path, "unreadable");
                    state.disk.problems.push(match kept {
                        Some(kept) => {
                            format!("Could not read {} ({err}); it is kept as {}", local_path.display(), kept.display())
                        }
                        None => format!("Could not read {}: {err}", local_path.display()),
                    });
                    None
                }
            },
            Err(_) => None,
        };
        state.disk.local = local.clone();
        let had_local = local.is_some();
        let mut local = local.unwrap_or_default();
        let migrating = legacy.is_some();
        if let Some(legacy) = legacy {
            state.absorb_legacy(legacy, &mut local, had_local);
        }
        state.apply_local(local);
        state.hide_missing();

        if migrating {
            match state.save(paths) {
                Ok(()) => {
                    if move_beside(&legacy_file, "migrated").is_none() {
                        state.disk.problems.push(format!(
                            "Moved the projects to {} but could not rename {}",
                            paths.projects_dir().display(),
                            legacy_file.display()
                        ));
                    }
                }
                Err(err) => state.disk.problems.push(format!(
                    "Could not write the projects in their new layout ({err:#}); {} is kept and read again next time",
                    legacy_file.display()
                )),
            }
        }
        // Conflict copies left while TJ wasn't running.
        state.rescan(paths);
        Ok(state)
    }

    /// Read every project's file (conflict copies are [`State::rescan`]'s), alphabetically;
    /// [`State::apply_local`] puts them in this machine's order.
    fn read_project_files(&mut self, paths: &Paths) {
        let mut found = Vec::new();
        for (entry, path) in list_projects(&paths.projects_dir()).unwrap_or_default() {
            let ProjectEntry::File(id) = entry else { continue };
            match read_project(&path, &id) {
                Ok(project) => {
                    if let Some(stamp) = stamp(&path) {
                        self.disk.stamps.insert(id.clone(), stamp);
                    }
                    self.disk.projects.insert(id, project.clone());
                    found.push(project);
                }
                // Left alone: never written over, as it was never read.
                Err(err) => self.disk.problems.push(format!("Could not read a project: {err:#}")),
            }
        }
        found.sort_by_key(|p| p.name.to_lowercase());
        self.projects = found;
    }

    /// Merge the single `state.json` of an earlier version in: its projects into those already
    /// in `projects/` (from another machine, or an earlier migration), and, unless this machine
    /// already has its own file, its selection, order and the rest into `local`.
    fn absorb_legacy(&mut self, legacy: State, local: &mut LocalFile, keep_local: bool) {
        if !keep_local {
            *local = LocalFile {
                order: legacy.projects.iter().map(|p| p.id.clone()).collect(),
                selected_thread: legacy.selected_thread,
                sidebar_collapsed: legacy.sidebar_collapsed,
                open_threads: legacy.open_threads,
                pinned: legacy.pinned,
                status_choice: legacy.status_choice,
                reminders: legacy.reminders,
                agent_models: legacy.agent_models,
                councils: legacy.councils,
                commands: BTreeMap::new(),
                watches: BTreeMap::new(),
                edits: BTreeMap::new(),
                areas: BTreeMap::new(),
            };
        }
        for mut project in legacy.projects {
            if let Some(area) = project.area_layout() {
                local.areas.entry(project.id.clone()).or_insert(area);
            }
            project.area = None;
            project.layout = None;
            match self.projects.iter_mut().find(|p| p.id == project.id) {
                Some(ours) => merge_project(ours, None, &project),
                None => self.projects.push(project),
            }
        }
    }

    /// Take this machine's file in: the sidebar's order (projects it doesn't list go at the
    /// end), the tabs and the rest.
    fn apply_local(&mut self, local: LocalFile) {
        let rank = |id: &str| local.order.iter().position(|o| o == id).unwrap_or(usize::MAX);
        self.projects.sort_by_key(|p| rank(&p.id));
        for project in &mut self.projects {
            project.area = local.areas.get(&project.id).cloned();
        }
        self.selected_thread = local.selected_thread;
        self.sidebar_collapsed = local.sidebar_collapsed;
        self.open_threads = local.open_threads;
        self.pinned = local.pinned;
        self.status_choice = local.status_choice;
        self.reminders = local.reminders;
        self.agent_models = local.agent_models;
        self.councils = local.councils;
        self.commands = local.commands;
        self.watches = local.watches;
        self.edits = local.edits;
    }

    /// Hide the projects whose folder isn't on this machine. Done at start, not while TJ runs:
    /// a folder that goes away under an open project leaves it be until the next start.
    fn hide_missing(&mut self) {
        let (here, missing): (Vec<Project>, Vec<Project>) =
            std::mem::take(&mut self.projects).into_iter().partition(|p| p.path.exists());
        self.projects = here;
        if self.selected_thread.as_ref().is_some_and(|id| missing.iter().any(|p| p.threads.iter().any(|t| &t.id == id)))
        {
            self.selected_thread = None;
        }
        self.hidden.extend(missing);
    }

    /// Bring back the hidden projects whose folder is on this machine now, at the end of the
    /// sidebar. True if any came back.
    pub fn show_found(&mut self) -> bool {
        let (found, missing): (Vec<Project>, Vec<Project>) =
            std::mem::take(&mut self.hidden).into_iter().partition(|p| p.path.exists());
        self.hidden = missing;
        let any = !found.is_empty();
        self.projects.extend(found);
        any
    }

    /// What went wrong reading or writing since last asked, for the window to show.
    pub fn take_problems(&mut self) -> Vec<String> {
        std::mem::take(&mut self.disk.problems)
    }

    /// Take in what changed in `projects/` since the last look: other machines' changes merged
    /// in ([`merge_project`]), their new projects added (hidden if the folder isn't here),
    /// Syncthing conflict copies merged into their project and deleted, and the projects whose
    /// file was deleted forgotten. What was merged is written back at once.
    pub fn rescan(&mut self, paths: &Paths) -> Rescan {
        let mut out = Rescan::default();
        // A folder that can't be listed says nothing about which projects were removed.
        let Some(entries) = list_projects(&paths.projects_dir()) else { return out };
        let mut present = HashSet::new();
        let mut conflicts = Vec::new();
        for (entry, path) in entries {
            let id = match entry {
                ProjectEntry::Conflict(id) => {
                    conflicts.push((id, path));
                    continue;
                }
                ProjectEntry::File(id) => id,
            };
            present.insert(id.clone());
            let now_stamp = stamp(&path);
            if now_stamp.is_some() && self.disk.stamps.get(&id) == now_stamp.as_ref() {
                continue;
            }
            // Unreadable (or caught mid-write): left alone, and read again when it changes.
            let Ok(theirs) = read_project(&path, &id) else { continue };
            if let Some(stamp) = now_stamp {
                self.disk.stamps.insert(id.clone(), stamp);
            }
            if self.disk.projects.get(&id) == Some(&theirs) {
                continue;
            }
            let base = self.disk.projects.insert(id, theirs.clone());
            self.take_in(theirs, base.as_ref());
            out.changed = true;
        }

        let gone: Vec<String> = self.disk.projects.keys().filter(|id| !present.contains(*id)).cloned().collect();
        for id in gone {
            self.disk.projects.remove(&id);
            self.disk.stamps.remove(&id);
            if let Some(project) = self.forget(&id) {
                out.removed.push(project);
                out.changed = true;
            }
        }

        let mut merged_conflicts = Vec::new();
        for (id, path) in conflicts {
            let Ok(theirs) = read_project(&path, &id) else { continue };
            self.take_in(theirs, None);
            merged_conflicts.push(path);
            out.changed = true;
        }

        if out.changed {
            match self.save(paths) {
                // Only once what they held is in the project's file.
                Ok(()) => {
                    for path in merged_conflicts {
                        let _ = fs::remove_file(path);
                    }
                }
                Err(err) => self.disk.problems.push(format!("Could not save merged projects: {err:#}")),
            }
        }
        out
    }

    /// Merge a copy of a project into the project it belongs to, or add it as a new one, at the
    /// end of the sidebar, or hidden if its folder isn't on this machine.
    fn take_in(&mut self, mut theirs: Project, base: Option<&Project>) {
        if let Some(ours) = self.projects.iter_mut().chain(self.hidden.iter_mut()).find(|p| p.id == theirs.id) {
            merge_project(ours, base, &theirs);
            return;
        }
        theirs.area = self.disk.local.as_ref().and_then(|l| l.areas.get(&theirs.id)).cloned();
        if theirs.path.exists() {
            self.projects.push(theirs);
        } else {
            self.hidden.push(theirs);
        }
    }

    /// Drop a project, shown or hidden, without touching its file.
    fn forget(&mut self, project_id: &str) -> Option<Project> {
        let project = if let Some(ix) = self.projects.iter().position(|p| p.id == project_id) {
            self.projects.remove(ix)
        } else {
            let ix = self.hidden.iter().position(|p| p.id == project_id)?;
            self.hidden.remove(ix)
        };
        if self.selected_thread.as_ref().is_some_and(|id| project.threads.iter().any(|t| &t.id == id)) {
            self.selected_thread = None;
        }
        Some(project)
    }

    /// Move an unreadable state file out of the way, to `state.json.unreadable-<unix time>` beside
    /// it, so the empty state started in its place can't save over it. Where it went, or `None`
    /// when there was no file or it couldn't be moved.
    pub fn set_aside(paths: &Paths) -> Option<PathBuf> {
        let file = paths.state_file();
        if !file.exists() {
            return None;
        }
        move_beside(&file, "unreadable")
    }

    /// Write what changed since the last save: the file of each project that differs from it
    /// (settings changed since are stamped now), the files of projects removed here deleted, and
    /// this machine's file. Each file is written in one step.
    pub fn save(&mut self, paths: &Paths) -> anyhow::Result<()> {
        let now = now();
        let mut failed = None;
        let disk = &mut self.disk;
        for project in self.projects.iter_mut().chain(self.hidden.iter_mut()) {
            // The tabs are this machine's; the older layout is never saved.
            let (area, layout) = (project.area.take(), project.layout.take());
            if let Some(base) = disk.projects.get(&project.id)
                && !same_settings(project, base)
            {
                project.settings_at = now.max(base.settings_at + 1);
            }
            if disk.projects.get(&project.id) != Some(&*project) {
                let file = paths.project_file(&project.id);
                match write_json(&file, &*project) {
                    Ok(()) => {
                        disk.projects.insert(project.id.clone(), project.clone());
                        if let Some(stamp) = stamp(&file) {
                            disk.stamps.insert(project.id.clone(), stamp);
                        }
                    }
                    Err(err) => failed = failed.or(Some(err)),
                }
            }
            (project.area, project.layout) = (area, layout);
        }

        let live: HashSet<&str> = self.projects.iter().chain(&self.hidden).map(|p| p.id.as_str()).collect();
        let removed: Vec<String> = disk.projects.keys().filter(|id| !live.contains(id.as_str())).cloned().collect();
        for id in removed {
            match fs::remove_file(paths.project_file(&id)) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => failed = failed.or(Some(err.into())),
                _ => {
                    disk.projects.remove(&id);
                    disk.stamps.remove(&id);
                }
            }
        }

        let local = self.local_file();
        if self.disk.local.as_ref() != Some(&local) {
            match write_json(&paths.local_file(), &local) {
                Ok(()) => self.disk.local = Some(local),
                Err(err) => failed = failed.or(Some(err)),
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// This machine's file, from the state.
    fn local_file(&self) -> LocalFile {
        let all = || self.projects.iter().chain(&self.hidden);
        LocalFile {
            order: all().map(|p| p.id.clone()).collect(),
            selected_thread: self.selected_thread.clone(),
            sidebar_collapsed: self.sidebar_collapsed,
            open_threads: self.open_threads.clone(),
            pinned: self.pinned.clone(),
            status_choice: self.status_choice,
            reminders: self.reminders.clone(),
            agent_models: self.agent_models.clone(),
            councils: self.councils.clone(),
            commands: self.commands.clone(),
            watches: self.watches.clone(),
            edits: self.edits.clone(),
            areas: all().filter_map(|p| Some((p.id.clone(), p.area_layout()?))).collect(),
        }
    }

    /// The project for `path`, adding it if it's new (or showing it again if it was hidden).
    #[cfg(test)]
    pub fn add_project(&mut self, path: &Path) -> &mut Project {
        self.add_project_with_default(path, None, None)
    }

    /// The project for `path`; if it's new, stamps its starting agent and account.
    /// An already-tracked project keeps its existing settings unchanged.
    pub fn add_project_with_default(
        &mut self,
        path: &Path,
        default_agent: Option<AgentKind>,
        default_account: Option<String>,
    ) -> &mut Project {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(ix) = self.projects.iter().position(|p| p.path == path) {
            return &mut self.projects[ix];
        }
        if let Some(ix) = self.hidden.iter().position(|p| p.path == path) {
            let project = self.hidden.remove(ix);
            self.projects.push(project);
            return self.projects.last_mut().unwrap();
        }
        let name = default_project_name(&path);
        self.projects.push(Project {
            id: new_id(),
            name,
            path,
            account: default_account,
            mode: None,
            model: None,
            effort: None,
            agent: default_agent,
            threads: Vec::new(),
            area: None,
            layout: None,
            image: None,
            github_account: None,
            github_merge_method: None,
            github_pull_after_merge: false,
            settings_at: 0,
            deleted_threads: Vec::new(),
        });
        self.projects.last_mut().unwrap()
    }

    pub fn project(&self, id: &str) -> Option<&Project> {
        self.projects.iter().find(|p| p.id == id)
    }
    pub fn project_mut(&mut self, id: &str) -> Option<&mut Project> {
        self.projects.iter_mut().find(|p| p.id == id)
    }

    /// The project holding `thread_id`, and the thread.
    pub fn thread(&self, thread_id: &str) -> Option<(&Project, &ThreadMeta)> {
        self.projects.iter().find_map(|p| p.threads.iter().find(|t| t.id == thread_id).map(|t| (p, t)))
    }
    pub fn thread_mut(&mut self, thread_id: &str) -> Option<&mut ThreadMeta> {
        self.projects.iter_mut().flat_map(|p| p.threads.iter_mut()).find(|t| t.id == thread_id)
    }

    pub fn new_thread(&mut self, project_id: &str) -> Option<String> {
        let now = now();
        let project = self.project_mut(project_id)?;
        let agent = project.agent.unwrap_or_default();
        let id = new_id();
        project.threads.insert(
            0,
            ThreadMeta {
                id: id.clone(),
                title: None,
                created_at: now,
                updated_at: now,
                session_id: None,
                session_account: None,
                resume_at: None,
                account: None,
                mode: None,
                model: None,
                effort: None,
                agent,
                handoff_from: None,
                archived: false,
                named: false,
                unseen: None,
            },
        );
        Some(id)
    }

    /// The user just messaged the thread: it was touched now and goes to the top of its
    /// project, and the project to the top of the list, so both lead with what was used last.
    pub fn touch_thread(&mut self, thread_id: &str) {
        let Some(px) = self.projects.iter().position(|p| p.threads.iter().any(|t| t.id == thread_id)) else {
            return;
        };
        let mut project = self.projects.remove(px);
        let ix = project.threads.iter().position(|t| t.id == thread_id).unwrap();
        let mut meta = project.threads.remove(ix);
        meta.updated_at = now();
        project.threads.insert(0, meta);
        self.projects.insert(0, project);
    }

    /// Forget a thread. Its files are deleted separately ([`Paths::delete_thread_files`]).
    pub fn remove_thread(&mut self, thread_id: &str) -> Option<ThreadMeta> {
        let project = self.projects.iter_mut().find(|p| p.threads.iter().any(|t| t.id == thread_id))?;
        let ix = project.threads.iter().position(|t| t.id == thread_id)?;
        if self.selected_thread.as_deref() == Some(thread_id) {
            self.selected_thread = None;
        }
        // Remembered, so another machine's copy of the project doesn't bring it back.
        project.deleted_threads.push(thread_id.to_string());
        Some(project.threads.remove(ix))
    }

    /// Forget a project and its threads (the project's folder is not touched). Its file is
    /// deleted on the next save, which removes it from the other machines too.
    pub fn remove_project(&mut self, project_id: &str) -> Option<Project> {
        let ix = self.projects.iter().position(|p| p.id == project_id)?;
        let project = self.projects.remove(ix);
        if self.selected_thread.as_ref().is_some_and(|id| project.threads.iter().any(|t| &t.id == id)) {
            self.selected_thread = None;
        }
        Some(project)
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Permission modes are stored by Claude's names ("default", "acceptEdits", ...).
mod mode_name {
    use super::PermissionMode;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(mode: &Option<PermissionMode>, s: S) -> Result<S::Ok, S::Error> {
        match mode {
            Some(mode) => s.serialize_some(mode.claude_name()),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PermissionMode>, D::Error> {
        Ok(Option::<String>::deserialize(d)?.and_then(|name| PermissionMode::from_claude_name(&name)))
    }
}

// ---------- transcripts ----------

/// One line of a thread's transcript file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Prompt {
        text: String,
        /// Attached images, as file names in the thread's `<id>.files/` folder.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
    },
    Event {
        event: AgentEvent,
    },
    Decision {
        request_id: String,
        outcome: String,
    },
    AgentSwitch {
        from: AgentKind,
        to: AgentKind,
    },
    /// The thread moved to another account (shown as a notice when replayed).
    AccountSwitch {
        from: String,
        to: String,
    },
    /// A new overview, covering the conversation up to `mark` (an index into its plain text).
    Overview {
        overview: crate::overview::Overview,
        mark: usize,
    },
    /// A short label for the user's message `message` (counted from 0), for the navigator.
    Label {
        message: usize,
        label: String,
    },
    /// The 80/20 summary that just appeared in Claude's text was made at `at` (Unix seconds).
    SummaryTime {
        at: i64,
    },
    /// The agent went to work: on the next record's message, or by itself. `id` names the turn's
    /// file snapshots (see [`crate::rewind`]).
    TurnStart {
        id: String,
    },
    /// The agent stopped working. `point` is where its session stood then, if it can be told.
    TurnEnd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        point: Option<crate::rewind::Point>,
    },
    /// The conversation went back to before message `prompt` (counted from 0); what was said
    /// from there on stays in the file but isn't part of it anymore. Also begins a fork.
    Rewound {
        prompt: usize,
        /// The agent's session couldn't go back, so a new one is told about the conversation.
        told: bool,
        /// What the thread has cost, the part left out included.
        cost_usd: f64,
        note: String,
    },
}

/// Appends records to a transcript file.
pub struct TranscriptWriter {
    file: fs::File,
}

impl TranscriptWriter {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self { file })
    }

    pub fn append(&mut self, record: &Record) -> anyhow::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        Ok(())
    }
}

/// Read a transcript, without what was rewound; lines that don't parse (a newer TJ, or a torn
/// last line) are skipped.
pub fn read_transcript(path: &Path) -> Vec<Record> {
    let Ok(file) = fs::File::open(path) else { return Vec::new() };
    let lines = BufReader::new(file).lines().map_while(Result::ok);
    crate::rewind::effective(lines.filter_map(|line| serde_json::from_str(&line).ok()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tj-test-{name}-{}", new_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn accounts_save_round_trips_pinned_identities() {
        let dir = temp_dir("accounts-save");
        let paths = Paths::in_dir(&dir);
        let accounts = Accounts {
            default: "personal".into(),
            accounts: vec![
                Account {
                    id: "personal".into(),
                    name: "Personal".into(),
                    config_dir: None,
                    expected: Some(crate::accounts::AccountIdentity {
                        email: Some("me@personal.test".into()),
                        account_uuid: Some("acc-1".into()),
                        org_uuid: Some("org-1".into()),
                        org_name: Some("Personal".into()),
                        plan: Some("max".into()),
                    }),
                },
                Account {
                    id: "work".into(),
                    name: "Work".into(),
                    config_dir: Some("~/.claude-work".into()),
                    expected: None,
                },
            ],
        };
        accounts.save(&paths).unwrap();
        let home = temp_dir("home-save");
        assert_eq!(Accounts::load_or_create(&paths, &home).unwrap(), accounts);
    }

    #[test]
    fn detects_extra_config_dirs_with_a_login() {
        let home = temp_dir("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".claude-work")).unwrap();
        fs::write(home.join(".claude-work/.credentials.json"), "{}").unwrap();
        fs::create_dir_all(home.join(".claude-empty")).unwrap(); // no login: ignored

        let accounts = Accounts::detect(&home);
        let names: Vec<_> = accounts.accounts.iter().map(|a| (a.id.as_str(), a.config_dir.as_deref())).collect();
        assert_eq!(names, vec![("default", None), ("work", Some("~/.claude-work"))]);
        assert_eq!(accounts.default, "default");
    }

    #[test]
    fn a_single_login_is_called_default() {
        let home = temp_dir("solo");
        let accounts = Accounts::detect(&home);
        assert_eq!(accounts.accounts.len(), 1);
        assert_eq!(accounts.accounts[0].name, "Default");
    }

    #[test]
    fn accounts_file_round_trips_and_is_created_once() {
        let dir = temp_dir("accounts");
        let paths = Paths::in_dir(&dir);
        let home = temp_dir("home2");
        let created = Accounts::load_or_create(&paths, &home).unwrap();
        let text = fs::read_to_string(paths.accounts_file()).unwrap();
        assert!(text.starts_with("# TJ's Claude accounts"));
        assert_eq!(Accounts::load_or_create(&paths, &home).unwrap(), created);
    }

    #[test]
    fn account_resolution_prefers_thread_then_project_then_default() {
        let accounts = Accounts {
            default: "personal".into(),
            accounts: vec![
                Account { id: "personal".into(), name: "Personal".into(), config_dir: None, expected: None },
                Account {
                    id: "work".into(),
                    name: "Work".into(),
                    config_dir: Some("~/.claude-work".into()),
                    expected: None,
                },
            ],
        };
        assert_eq!(accounts.resolve(None, None).id, "personal");
        assert_eq!(accounts.resolve(None, Some("work")).id, "work");
        assert_eq!(accounts.resolve(Some("personal"), Some("work")).id, "personal");
        assert_eq!(accounts.resolve(Some("gone"), Some("work")).id, "work");
        let home = PathBuf::from("/home/me");
        assert_eq!(accounts.get("work").unwrap().config_path(&home), Some(PathBuf::from("/home/me/.claude-work")));
    }

    #[test]
    fn state_round_trips_with_modes_by_claude_name() {
        let dir = temp_dir("state");
        let paths = Paths::in_dir(&dir);
        let mut state = State::default();
        let project_id = {
            let project = state.add_project(&dir);
            project.mode = Some(PermissionMode::AcceptEdits);
            project.id.clone()
        };
        assert_eq!(state.add_project(&dir).id, project_id, "adding the same folder twice reuses it");
        let thread = state.new_thread(&project_id).unwrap();
        state.thread_mut(&thread).unwrap().account = Some("work".into());
        state.save(&paths).unwrap();

        let text = fs::read_to_string(paths.project_file(&project_id)).unwrap();
        assert!(text.contains("\"acceptEdits\""));
        assert!(!paths.state_file().exists(), "the single state file is gone");
        assert_eq!(State::load(&paths).unwrap(), state);
    }

    #[test]
    fn a_tab_from_another_build_doesnt_make_the_state_unreadable() {
        let dir = temp_dir("state-unknown-tab");
        let paths = Paths::in_dir(&dir);
        fs::create_dir_all(&paths.data_dir).unwrap();
        let text = r#"{"projects": [{"id": "p1", "name": "demo", "path": "DIR", "threads": [
            {"id": "t1", "title": "Kept", "created_at": 1, "updated_at": 2}],
            "area": {"tabs": [{"kind": "pane", "view": {"kind": "agent"}},
                              {"kind": "pane", "view": {"kind": "usage"}},
                              {"kind": "pane", "view": {"kind": "someday", "with": "fields"}}], "active": 0}}]}"#;
        fs::write(paths.state_file(), text.replace("DIR", &dir.display().to_string())).unwrap();

        let state = State::load(&paths).unwrap();
        assert_eq!(state.projects[0].threads[0].title.as_deref(), Some("Kept"));
        let tabs = &state.projects[0].area.as_ref().unwrap().tabs;
        assert_eq!(tabs[1], SplitLayout::Pane { view: TabState::Unknown });
        assert_eq!(tabs[2], SplitLayout::Pane { view: TabState::Unknown });
    }

    #[test]
    fn an_unreadable_state_file_is_set_aside_not_saved_over() {
        let dir = temp_dir("state-unreadable");
        let paths = Paths::in_dir(&dir);
        fs::create_dir_all(&paths.data_dir).unwrap();
        fs::write(paths.state_file(), "{not json").unwrap();
        assert!(State::load(&paths).is_err());

        let kept = State::set_aside(&paths).unwrap();
        assert_eq!(fs::read_to_string(&kept).unwrap(), "{not json");
        assert!(!paths.state_file().exists());
        let mut fresh = State::load(&paths).unwrap();
        fresh.save(&paths).unwrap();
        assert_eq!(fs::read_to_string(&kept).unwrap(), "{not json", "saving afresh leaves it alone");
        fs::write(paths.state_file(), "{not json").unwrap();
        let again = State::set_aside(&paths).unwrap();
        assert_ne!(again, kept, "a second one in the same second gets its own name");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "{not json");
        assert_eq!(State::set_aside(&paths), None, "with no file there's nothing to move");
    }

    /// A thread as TJ saves it.
    fn thread(id: &str, title: &str, updated_at: u64) -> ThreadMeta {
        ThreadMeta {
            id: id.into(),
            title: Some(title.into()),
            created_at: 1,
            updated_at,
            session_id: None,
            session_account: None,
            resume_at: None,
            account: None,
            mode: None,
            model: None,
            effort: None,
            agent: AgentKind::Claude,
            handoff_from: None,
            archived: false,
            named: false,
            unseen: None,
        }
    }

    /// What another machine would write as the project's file: `change` applied to it as it
    /// is on disk now.
    fn write_as_other_machine(paths: &Paths, id: &str, change: impl FnOnce(&mut Project)) {
        let file = paths.project_file(id);
        let mut project: Project = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        change(&mut project);
        // Syncthing writes a temporary file and renames it over the old one.
        let tmp = file.with_file_name(format!(".syncthing.{id}.json.tmp"));
        fs::write(&tmp, serde_json::to_vec_pretty(&project).unwrap()).unwrap();
        fs::rename(&tmp, &file).unwrap();
    }

    fn titles(project: &Project) -> Vec<&str> {
        project.threads.iter().map(|t| t.title.as_deref().unwrap_or("")).collect()
    }

    #[test]
    fn project_files_are_told_from_conflict_copies_and_temporary_files() {
        assert_eq!(project_entry("abc123.json"), Some(ProjectEntry::File("abc123".into())));
        assert_eq!(
            project_entry("abc123.sync-conflict-20261202-200101-EJXB6EA.json"),
            Some(ProjectEntry::Conflict("abc123".into()))
        );
        assert_eq!(project_entry(".syncthing.abc123.json.tmp"), None);
        assert_eq!(project_entry("abc123.json.4242.tmp"), None);
        assert_eq!(project_entry("abc123.json.migrated-1"), None);
        assert_eq!(project_entry("notes.txt"), None);
    }

    #[test]
    fn an_old_state_file_is_migrated_without_losing_anything() {
        let dir = temp_dir("migrate");
        let paths = Paths::in_dir(&dir);
        fs::create_dir_all(&paths.data_dir).unwrap();
        let (app, lib) = (dir.join("app"), dir.join("lib"));
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&lib).unwrap();
        // As earlier versions wrote it: settings, threads (one with an `unseen` mark, one
        // archived), tabs in both the current and the older form, and a project whose folder is
        // on another machine only.
        let text = r#"{
          "projects": [
            {"id": "p-app", "name": "App", "path": "APP", "account": "work", "mode": "acceptEdits",
             "model": "opus", "effort": "high", "agent": "claude",
             "threads": [
               {"id": "t1", "title": "Fix login", "created_at": 10, "updated_at": 50, "session_id": "s1",
                "session_account": "work", "account": null, "mode": null, "model": null, "effort": null,
                "agent": "claude", "unseen": {"kind": "finished", "detail": "Done", "at": 49}},
               {"id": "t2", "title": "Old", "created_at": 5, "updated_at": 20, "session_id": null,
                "session_account": null, "account": null, "mode": "plan", "model": null, "effort": null,
                "agent": "claude", "archived": true, "named": true}
             ],
             "area": {"tabs": [{"kind": "pane", "view": {"kind": "agent"}},
                               {"kind": "pane", "view": {"kind": "terminal", "cwd": "APP"}}], "active": 1},
             "github_merge_method": "squash", "github_pull_after_merge": true},
            {"id": "p-sp11", "name": "sp11-omarchy", "path": "/nonexistent-tj-test/sp11-omarchy", "account": null,
             "mode": null, "model": null, "effort": null,
             "threads": [{"id": "t3", "title": "Battery", "created_at": 1, "updated_at": 2, "session_id": null,
                          "session_account": null, "account": null, "mode": null, "model": null, "effort": null,
                          "agent": "claude"}]},
            {"id": "p-lib", "name": "lib", "path": "LIB", "account": null, "mode": null, "model": null,
             "effort": null, "threads": [],
             "layout": {"kind": "pane", "tabs": [{"kind": "agent"}, {"kind": "review"}], "active": 0}}
          ],
          "selected_thread": "t1", "sidebar_collapsed": true, "status_choice": false,
          "reminders": [{"thread_id": "t1", "due": 99}],
          "agent_models": {"antigravity": [{"value": "m", "name": "M", "description": "", "efforts": []}]}
        }"#
        .replace("APP", &app.display().to_string())
        .replace("LIB", &lib.display().to_string());
        fs::write(paths.state_file(), &text).unwrap();
        let old: State = serde_json::from_str(&text).unwrap();

        let state = State::load(&paths).unwrap();

        // The old file is kept, renamed, exactly as it was.
        assert!(!paths.state_file().exists());
        let kept: Vec<PathBuf> = fs::read_dir(&paths.data_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("state.json.migrated-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read_to_string(&kept[0]).unwrap(), text);

        // Every project has its file, with every thread as it was and no tabs.
        for project in &old.projects {
            let saved: Project =
                serde_json::from_str(&fs::read_to_string(paths.project_file(&project.id)).unwrap()).unwrap();
            assert_eq!(saved.threads, project.threads, "{}", project.id);
            assert!(same_settings(&saved, project), "{}", project.id);
            assert_eq!((saved.area, saved.layout), (None, None));
        }
        let app_file = fs::read_to_string(paths.project_file("p-app")).unwrap();
        assert!(app_file.contains("\"unseen\"") && !app_file.contains("\"area\""), "{app_file}");

        // The project whose folder isn't here is hidden; the others are shown in their order.
        let ids = |list: &[Project]| list.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&state.projects), vec!["p-app", "p-lib"]);
        assert_eq!(ids(&state.hidden), vec!["p-sp11"]);
        assert_eq!(state.hidden[0].threads[0].title.as_deref(), Some("Battery"));
        let app_project = &state.projects[0];
        assert_eq!(
            app_project.threads[0].unseen.as_ref().map(|u| u.kind),
            Some(crate::attention::AttentionKind::Finished)
        );
        assert_eq!(app_project.mode, Some(PermissionMode::AcceptEdits));

        // What was this machine's is in its own file, tabs included (the older form converted).
        assert_eq!(state.selected_thread.as_deref(), Some("t1"));
        assert!(state.sidebar_collapsed);
        assert_eq!(state.status_choice, Some(false));
        assert_eq!(state.reminders, old.reminders);
        assert_eq!(state.agent_models, old.agent_models);
        assert_eq!(app_project.area, old.projects[0].area);
        assert_eq!(state.projects[1].area, old.projects[2].area_layout());
        let local = fs::read_to_string(paths.local_file()).unwrap();
        assert!(local.contains("\"terminal\"") && local.contains("p-sp11"), "{local}");

        // Loading again reads the same from the new layout, and writes nothing.
        let stamps: Vec<_> = old.projects.iter().map(|p| stamp(&paths.project_file(&p.id))).collect();
        let again = State::load(&paths).unwrap();
        assert_eq!(again, state);
        assert_eq!(again.hidden, state.hidden);
        assert_eq!(stamps, old.projects.iter().map(|p| stamp(&paths.project_file(&p.id))).collect::<Vec<_>>());
    }

    /// Migrate a copy of a real `state.json` and check nothing is lost:
    /// `TJ_MIGRATE_FROM=~/.local/share/tj/state.json cargo test -- --ignored a_real_state_file`.
    /// The file is only read; the migration runs on a copy in a temporary folder.
    #[test]
    #[ignore]
    fn a_real_state_file_migrates_without_loss() {
        let Some(source) = std::env::var_os("TJ_MIGRATE_FROM") else { return };
        let dir = temp_dir("real-migration");
        let paths = Paths::in_dir(&dir);
        fs::create_dir_all(&paths.data_dir).unwrap();
        fs::copy(&source, paths.state_file()).unwrap();
        let text = fs::read_to_string(paths.state_file()).unwrap();
        let old: State = serde_json::from_str(&text).unwrap();
        let old_json: serde_json::Value = serde_json::from_str(&text).unwrap();

        let state = State::load(&paths).unwrap();
        assert!(!paths.state_file().exists());
        let all: Vec<&Project> = state.projects.iter().chain(&state.hidden).collect();
        assert_eq!(all.len(), old.projects.len());
        for (project, raw) in old.projects.iter().zip(old_json["projects"].as_array().unwrap()) {
            let saved: Project =
                serde_json::from_str(&fs::read_to_string(paths.project_file(&project.id)).unwrap()).unwrap();
            assert_eq!(saved.threads, project.threads, "{}", project.name);
            assert!(same_settings(&saved, project), "{}", project.name);
            let shown = all.iter().find(|p| p.id == project.id).unwrap();
            assert_eq!(shown.threads, project.threads);
            assert_eq!(shown.area_layout(), project.area_layout(), "{}", project.name);
            // Every field the old file had for each thread is in the new file, unchanged.
            let new_raw: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(paths.project_file(&project.id)).unwrap()).unwrap();
            for (old_t, new_t) in raw["threads"].as_array().unwrap().iter().zip(new_raw["threads"].as_array().unwrap())
            {
                for (key, value) in old_t.as_object().unwrap() {
                    let kept = new_t.get(key).unwrap_or(&serde_json::Value::Null);
                    assert_eq!(kept, value, "{} thread {} field {key}", project.name, old_t["id"]);
                }
            }
        }
        assert_eq!(state.reminders, old.reminders);
        assert_eq!(state.agent_models, old.agent_models);
        assert_eq!((state.sidebar_collapsed, state.status_choice), (old.sidebar_collapsed, old.status_choice));
        let selected_hidden =
            state.hidden.iter().any(|p| p.threads.iter().any(|t| Some(&t.id) == old.selected_thread.as_ref()));
        if !selected_hidden {
            assert_eq!(state.selected_thread, old.selected_thread);
        }
        let threads: usize = all.iter().map(|p| p.threads.len()).sum();
        eprintln!(
            "migrated {} projects ({} shown, {} hidden: {:?}) and {threads} threads into {}",
            all.len(),
            state.projects.len(),
            state.hidden.len(),
            state.hidden.iter().map(|p| p.path.display().to_string()).collect::<Vec<_>>(),
            dir.display()
        );
    }

    #[test]
    fn another_machines_changes_are_merged_not_taken_wholesale() {
        let dir = temp_dir("merge");
        let paths = Paths::in_dir(&dir);
        let mut state = State::default();
        let id = state.add_project(&dir).id.clone();
        {
            let project = state.project_mut(&id).unwrap();
            project.threads = vec![thread("a", "Renamed there", 30), thread("b", "Deleted there", 20)];
        }
        state.save(&paths).unwrap();

        // Meanwhile this machine starts a thread...
        let mine = state.new_thread(&id).unwrap();
        state.thread_mut(&mine).unwrap().title = Some("Mine".into());
        state.save(&paths).unwrap();
        // ...and another, which hasn't seen it, writes its own copy of the project over it:
        // a new thread, a rename (which doesn't touch a thread), a deletion and a new model.
        write_as_other_machine(&paths, &id, |p| {
            p.threads.retain(|t| t.id != mine && t.id != "b");
            p.threads[0].title = Some("Renamed elsewhere".into());
            p.threads.insert(0, thread("c", "Theirs", now() + 5));
            p.deleted_threads.push("b".into());
            p.model = Some("sonnet".into());
            p.settings_at = now() + 5;
        });

        let rescan = state.rescan(&paths);
        assert!(rescan.changed && rescan.removed.is_empty());
        let project = state.project(&id).unwrap();
        assert_eq!(titles(project), vec!["Theirs", "Mine", "Renamed elsewhere"]);
        assert_eq!(project.model.as_deref(), Some("sonnet"));
        assert_eq!(project.deleted_threads, vec!["b".to_string()]);
        // The merge is written back, for the other machine to take in.
        let saved: Project = serde_json::from_str(&fs::read_to_string(paths.project_file(&id)).unwrap()).unwrap();
        assert_eq!(saved.threads, project.threads);

        // A change here wins over an older one from there.
        state.project_mut(&id).unwrap().model = Some("opus".into());
        state.save(&paths).unwrap();
        write_as_other_machine(&paths, &id, |p| {
            p.model = Some("haiku".into());
            p.settings_at = 1;
            p.threads.push(thread("b", "Deleted there", 20));
        });
        state.rescan(&paths);
        let project = state.project(&id).unwrap();
        assert_eq!(project.model.as_deref(), Some("opus"));
        assert!(project.threads.iter().all(|t| t.id != "b"), "a deleted thread doesn't come back");

        // Nothing changed: nothing is read or written.
        let before = stamp(&paths.project_file(&id));
        assert!(!state.rescan(&paths).changed);
        state.save(&paths).unwrap();
        assert_eq!(stamp(&paths.project_file(&id)), before);
    }

    #[test]
    fn only_the_project_that_changed_is_written() {
        let dir = temp_dir("write-one");
        let paths = Paths::in_dir(&dir);
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let mut state = State::default();
        let a = state.add_project(&a).id.clone();
        let b = state.add_project(&b).id.clone();
        state.save(&paths).unwrap();
        let b_before = stamp(&paths.project_file(&b));
        state.new_thread(&a);
        state.touch_thread(&state.project(&a).unwrap().threads[0].id.clone());
        state.sidebar_collapsed = true;
        state.pinned = Some(vec!["ecosystem:eco".into()]);
        state.save(&paths).unwrap();
        assert_eq!(State::load(&paths).unwrap().pinned, state.pinned);
        assert_eq!(stamp(&paths.project_file(&b)), b_before);
        let local = fs::read_to_string(paths.local_file()).unwrap();
        assert!(local.contains("\"sidebar_collapsed\": true"), "{local}");
    }

    #[test]
    fn a_conflict_copy_is_merged_into_its_project_and_deleted() {
        let dir = temp_dir("conflict");
        let paths = Paths::in_dir(&dir);
        let mut state = State::default();
        let id = state.add_project(&dir).id.clone();
        state.project_mut(&id).unwrap().threads = vec![thread("a", "Here", 10)];
        state.save(&paths).unwrap();

        // Two machines saved the project at once; Syncthing kept one and set the other aside.
        let mut losing = state.project(&id).unwrap().clone();
        losing.area = None;
        losing.threads = vec![thread("b", "There", 20), thread("a", "Here, renamed there", 15)];
        let copy = paths.projects_dir().join(format!("{id}.sync-conflict-20261202-200101-EJXB6EA.json"));
        fs::write(&copy, serde_json::to_vec_pretty(&losing).unwrap()).unwrap();

        let rescan = state.rescan(&paths);
        assert!(rescan.changed);
        assert!(!copy.exists(), "the copy is deleted once merged");
        assert_eq!(state.projects.len(), 1, "the copy is not a project of its own");
        assert_eq!(titles(state.project(&id).unwrap()), vec!["There", "Here, renamed there"]);
        let saved: Project = serde_json::from_str(&fs::read_to_string(paths.project_file(&id)).unwrap()).unwrap();
        assert_eq!(saved.threads.len(), 2);

        // One left while TJ wasn't running is merged at start.
        losing.threads = vec![thread("c", "Offline", 30)];
        fs::write(&copy, serde_json::to_vec_pretty(&losing).unwrap()).unwrap();
        let loaded = State::load(&paths).unwrap();
        assert!(!copy.exists());
        assert_eq!(loaded.projects.len(), 1);
        assert_eq!(titles(&loaded.projects[0]), vec!["Offline", "There", "Here, renamed there"]);
    }

    #[test]
    fn a_project_whose_folder_isnt_here_is_hidden_and_left_alone() {
        let dir = temp_dir("hidden");
        let paths = Paths::in_dir(&dir);
        let here = dir.join("here");
        fs::create_dir_all(&here).unwrap();
        let away = dir.join("only-on-another-machine");
        let mut state = State::default();
        let here_id = state.add_project(&here).id.clone();
        let away_id = state.add_project(&away).id.clone();
        state.new_thread(&here_id).unwrap();
        let away_thread = state.new_thread(&away_id).unwrap();
        state.selected_thread = Some(away_thread.clone());
        state.save(&paths).unwrap();
        let away_file = fs::read(paths.project_file(&away_id)).unwrap();

        let mut state = State::load(&paths).unwrap();
        assert_eq!(state.projects.iter().map(|p| p.id.clone()).collect::<Vec<_>>(), vec![here_id.clone()]);
        assert_eq!(state.hidden.len(), 1);
        assert_eq!(state.selected_thread, None, "something else is picked");
        assert!(state.thread(&away_thread).is_none(), "its threads aren't shown");
        state.new_thread(&here_id).unwrap();
        state.save(&paths).unwrap();
        assert_eq!(fs::read(paths.project_file(&away_id)).unwrap(), away_file, "its file is untouched");

        // Its folder turns up: it's shown again, with its threads.
        assert!(!state.show_found());
        fs::create_dir_all(&away).unwrap();
        assert!(state.show_found());
        assert!(state.hidden.is_empty());
        assert_eq!(state.projects.last().unwrap().id, away_id);
        assert!(state.thread(&away_thread).is_some());

        // A project another machine adds is hidden too, if its folder isn't here.
        let mut other = state.project(&here_id).unwrap().clone();
        other.id = "from-elsewhere".into();
        other.path = dir.join("elsewhere");
        other.threads.clear();
        fs::write(paths.project_file("from-elsewhere"), serde_json::to_vec(&other).unwrap()).unwrap();
        assert!(state.rescan(&paths).changed);
        assert_eq!(state.hidden.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["from-elsewhere"]);
    }

    #[test]
    fn a_project_deleted_on_another_machine_is_forgotten_not_written_back() {
        let dir = temp_dir("deleted");
        let paths = Paths::in_dir(&dir);
        let mut state = State::default();
        let id = state.add_project(&dir).id.clone();
        let thread = state.new_thread(&id).unwrap();
        state.selected_thread = Some(thread);
        state.save(&paths).unwrap();

        fs::remove_file(paths.project_file(&id)).unwrap();
        let rescan = state.rescan(&paths);
        assert_eq!(rescan.removed.iter().map(|p| p.id.clone()).collect::<Vec<_>>(), vec![id.clone()]);
        assert!(state.projects.is_empty());
        assert_eq!(state.selected_thread, None);
        state.save(&paths).unwrap();
        assert!(!paths.project_file(&id).exists(), "not brought back by the next save");

        // Removed here: its file is deleted, so the other machines drop it too.
        let id = state.add_project(&dir).id.clone();
        state.save(&paths).unwrap();
        assert!(paths.project_file(&id).exists());
        state.remove_project(&id);
        state.save(&paths).unwrap();
        assert!(!paths.project_file(&id).exists());
    }

    #[test]
    fn recent_sessions_exclude_the_draft_and_archives_and_history_holds_the_rest() {
        let mut state = State::default();
        let project = state.add_project(&temp_dir("split")).id.clone();
        // Eight threads; the newest is first. Each was touched one second after the last.
        let ids: Vec<String> = (0..8).map(|_| state.new_thread(&project).unwrap()).collect();
        for (n, id) in ids.iter().enumerate() {
            state.thread_mut(id).unwrap().updated_at = n as u64;
        }
        state.thread_mut(&ids[3]).unwrap().archived = true;
        let threads = &state.project(&project).unwrap().threads;
        let names = |list: Vec<&ThreadMeta>| list.into_iter().map(|t| t.id.clone()).collect::<Vec<_>>();

        let (shown, history) = recent_threads(threads, None);
        assert_eq!(names(shown), vec![ids[7].clone(), ids[6].clone(), ids[5].clone(), ids[4].clone(), ids[2].clone()]);
        assert_eq!(names(history), vec![ids[1].clone(), ids[0].clone()], "archived threads are in neither");

        let (shown, history) = recent_threads(threads, Some(&ids[7]));
        assert_eq!(shown.len(), 5);
        assert_eq!(shown[4].id, ids[1]);
        assert_eq!(names(history), vec![ids[0].clone()]);

        // Messaging a thread from history brings it back to the top.
        state.touch_thread(&ids[0]);
        let threads = &state.project(&project).unwrap().threads;
        assert_eq!(threads[0].id, ids[0]);
        assert!(threads[0].updated_at > 7);
        assert_eq!(names(recent_threads(threads, None).1), vec![ids[2].clone(), ids[1].clone()]);
    }

    #[test]
    fn messaging_a_thread_brings_its_project_to_the_top() {
        let mut state = State::default();
        let first = state.add_project(&temp_dir("top-a")).id.clone();
        let second = state.add_project(&temp_dir("top-b")).id.clone();
        let third = state.add_project(&temp_dir("top-c")).id.clone();
        let thread = state.new_thread(&third).unwrap();
        let order = |s: &State| s.projects.iter().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(order(&state), vec![first.clone(), second.clone(), third.clone()]);

        state.touch_thread(&thread);
        assert_eq!(order(&state), vec![third.clone(), first.clone(), second.clone()]);

        // An unknown thread moves nothing.
        state.touch_thread("missing");
        assert_eq!(order(&state), vec![third, first, second]);
    }

    #[test]
    fn transcripts_append_and_skip_bad_lines() {
        let dir = temp_dir("transcript");
        let path = dir.join("t.jsonl");
        let mut writer = TranscriptWriter::open(&path).unwrap();
        writer.append(&Record::Prompt { text: "hi".into(), images: vec![] }).unwrap();
        writer.append(&Record::Event { event: AgentEvent::TextDelta("hello".into()) }).unwrap();
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"kind\":\"torn").unwrap();
        assert_eq!(
            read_transcript(&path),
            vec![
                Record::Prompt { text: "hi".into(), images: vec![] },
                Record::Event { event: AgentEvent::TextDelta("hello".into()) }
            ]
        );
    }
}

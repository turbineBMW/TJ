//! What TJ keeps on disk: accounts, projects and their threads, and each thread's transcript.
//!
//! - `$XDG_CONFIG_HOME/tj/accounts.toml`: the Claude accounts. Hand-editable; created on
//!   first run from the config directories found in the home folder.
//! - `$XDG_DATA_HOME/tj/state.json`: projects, threads and what was selected.
//! - `$XDG_DATA_HOME/tj/threads/<id>.jsonl`: one transcript per thread, replayed on open.
//! - `$XDG_DATA_HOME/tj/project-images/`: copies of the pictures chosen for projects.
//!
//! Set `TJ_HOME` to keep all of it in one folder instead (tests and trial runs).

use std::{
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
    pub fn state_file(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }
    /// The accounts' last usage and the models' context windows.
    pub fn usage_file(&self) -> PathBuf {
        self.data_dir.join("usage.json")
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

/// How many of a project's threads the sidebar lists; the rest are in its history.
pub const SIDEBAR_THREADS: usize = 5;

/// A project's unarchived threads, split into those the sidebar lists and those only its
/// history shows. The sidebar takes the first [`SIDEBAR_THREADS`], plus any later one `pinned`
/// keeps there (the open thread, one working or waiting for the user). History is newest
/// first by when each thread was last touched.
pub fn split_threads(
    threads: &[ThreadMeta],
    pinned: impl Fn(&ThreadMeta) -> bool,
) -> (Vec<&ThreadMeta>, Vec<&ThreadMeta>) {
    let (mut shown, mut history) = (Vec::new(), Vec::new());
    for (ix, meta) in threads.iter().filter(|t| !t.archived).enumerate() {
        if ix < SIDEBAR_THREADS || pinned(meta) {
            shown.push(meta);
        } else {
            history.push(meta);
        }
    }
    history.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
    (shown, history)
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

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub projects: Vec<Project>,
    #[serde(default)]
    pub selected_thread: Option<String>,
    /// The sidebar is folded away (Ctrl+Shift+S, or the button at the left of the top bar).
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// The status column at the right hidden by hand (`Some(false)`); `None` (or legacy
    /// `Some(true)`) shows it whenever the window is wide enough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_choice: Option<bool>,
    /// Notifications to show again later (picked on a notification).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reminders: Vec<Reminder>,
    /// The models each agent that lists them only in a running session offered last
    /// (Antigravity), so a new thread's model menu has them before its first message.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub agent_models: std::collections::HashMap<AgentKind, Vec<crate::agent::ModelChoice>>,
}

/// The default display name for a project folder (its final path segment, or the full path).
pub fn default_project_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string())
}

impl State {
    pub fn load(paths: &Paths) -> anyhow::Result<Self> {
        let file = paths.state_file();
        if !file.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&file)?;
        serde_json::from_str(&text).with_context(|| format!("reading {}", file.display()))
    }

    /// Move an unreadable state file out of the way, to `state.json.unreadable-<unix time>` beside
    /// it, so the empty state started in its place can't save over it. Where it went, or `None`
    /// when there was no file or it couldn't be moved.
    pub fn set_aside(paths: &Paths) -> Option<PathBuf> {
        let file = paths.state_file();
        if !file.exists() {
            return None;
        }
        // Never onto an earlier one, from a restart in the same second.
        let stamp = now();
        let kept = (0..)
            .map(|n| match n {
                0 => file.with_file_name(format!("state.json.unreadable-{stamp}")),
                n => file.with_file_name(format!("state.json.unreadable-{stamp}-{n}")),
            })
            .find(|p| !p.exists())?;
        fs::rename(&file, &kept).ok()?;
        Some(kept)
    }

    /// Write atomically: a crash mid-save never leaves a half-written state file.
    pub fn save(&self, paths: &Paths) -> anyhow::Result<()> {
        fs::create_dir_all(&paths.data_dir)?;
        let file = paths.state_file();
        let tmp = file.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, &file)?;
        Ok(())
    }

    /// The project for `path`, adding it if it's new.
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
                account: None,
                mode: None,
                model: None,
                effort: None,
                agent,
                archived: false,
                named: false,
                unseen: None,
            },
        );
        Some(id)
    }

    /// The user just messaged the thread: it was touched now and goes to the top of its
    /// project, and the project to the top of the sidebar, so both lists lead with what was
    /// used last.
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
        Some(project.threads.remove(ix))
    }

    /// Forget a project and its threads (the project's folder is not touched).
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

/// Read a transcript; lines that don't parse (a newer TJ, or a torn last line) are skipped.
pub fn read_transcript(path: &Path) -> Vec<Record> {
    let Ok(file) = fs::File::open(path) else { return Vec::new() };
    BufReader::new(file).lines().map_while(Result::ok).filter_map(|line| serde_json::from_str(&line).ok()).collect()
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

        let text = fs::read_to_string(paths.state_file()).unwrap();
        assert!(text.contains("\"acceptEdits\""));
        assert_eq!(State::load(&paths).unwrap(), state);
    }

    #[test]
    fn a_tab_from_another_build_doesnt_make_the_state_unreadable() {
        let dir = temp_dir("state-unknown-tab");
        let paths = Paths::in_dir(&dir);
        fs::create_dir_all(&paths.data_dir).unwrap();
        let text = r#"{"projects": [{"id": "p1", "name": "demo", "path": "/demo", "threads": [
            {"id": "t1", "title": "Kept", "created_at": 1, "updated_at": 2}],
            "area": {"tabs": [{"kind": "pane", "view": {"kind": "agent"}},
                              {"kind": "pane", "view": {"kind": "prs"}},
                              {"kind": "pane", "view": {"kind": "someday", "with": "fields"}}], "active": 0}}]}"#;
        fs::write(paths.state_file(), text).unwrap();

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
        State::default().save(&paths).unwrap();
        assert_eq!(fs::read_to_string(&kept).unwrap(), "{not json", "saving afresh leaves it alone");
        let again = State::set_aside(&paths).unwrap();
        assert_ne!(again, kept, "a second one in the same second gets its own name");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "{not json");
        assert_eq!(State::set_aside(&paths), None, "with no file there's nothing to move");
    }

    #[test]
    fn the_sidebar_lists_five_threads_and_history_holds_the_rest() {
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

        let (shown, history) = split_threads(threads, |_| false);
        assert_eq!(names(shown), vec![ids[7].clone(), ids[6].clone(), ids[5].clone(), ids[4].clone(), ids[2].clone()]);
        assert_eq!(names(history), vec![ids[1].clone(), ids[0].clone()], "archived threads are in neither");

        // A pinned thread from history stays in the sidebar, after the five.
        let (shown, history) = split_threads(threads, |t| t.id == ids[0]);
        assert_eq!(shown.len(), 6);
        assert_eq!(shown[5].id, ids[0]);
        assert_eq!(names(history), vec![ids[1].clone()]);

        // Messaging a thread from history brings it back to the top.
        state.touch_thread(&ids[0]);
        let threads = &state.project(&project).unwrap().threads;
        assert_eq!(threads[0].id, ids[0]);
        assert!(threads[0].updated_at > 7);
        assert_eq!(names(split_threads(threads, |_| false).1), vec![ids[2].clone(), ids[1].clone()]);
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

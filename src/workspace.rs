//! The window: a full-height sidebar of projects and threads, and the project's panes, where
//! the agent (the picked thread with its status column), terminals, the review and the
//! project's GitHub page are tabs.
//! Laid out like a GNOME app: no title bar; the headers move it.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariant, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::agent::{AgentEvent, AgentKind, acp::AcpOptions, claude::SessionOptions};
use crate::agent_slot::{AgentSlot, AgentSlotEvent};
use crate::attention::{self, Attention, AttentionKind, Reminder};
use crate::changes::CheckoutStatus;
use crate::changes::{ProjectChanges, ReviewEvent, ReviewView, Summarizer};
use crate::github_view::{GitHubEvent, GitHubView};
use crate::notes::NotesStore;
use crate::notes_view::{NotesEvent, NotesView};
use crate::panes::{FLOAT_HEIGHT, FLOAT_INSET, PaneEvent, Panes, Start};
use crate::prs_view::{PrsEvent, PrsView};
use crate::settings::Settings;
use crate::store::SplitDirection;
use crate::store::{self, Accounts, Paths, State};
use crate::thread::{
    self, Backend, MenuContext, Status, ThreadAction, ThreadChanged, ThreadNeedsYou, ThreadOpenedPrs, ThreadSent,
    ThreadSetup, ThreadView,
};
use gpui_kit::assets::IconName;

pub(crate) mod council_view;
mod ecosystems;
mod publish;
mod rewind;
mod watching;
mod worktrees;
use publish::Page as ProjectPage;

/// How wide the sidebar is. The status column on the other side matches it.
pub const SIDEBAR_WIDTH: f32 = 302.0;
/// Minimum content width kept beside docked sidebars. When the window gets too narrow to keep
/// this alongside both sidebars, the left projects/threads sidebar hides first; when it still
/// wouldn't fit beside the overview/status column alone, the status column hides second.
const CONTENT_MIN_WIDTH: f32 = 640.0;
const HEADER_HEIGHT: f32 = 46.0;
/// Brief grace period after leaving a hover trigger button before closing its overlay, so a
/// diagonal move down into the overlay panel doesn't flicker closed across the header gap.
const HOVER_TRIGGER_GRACE: Duration = Duration::from_millis(120);
/// Wait this long before automatically retrying a failed background usage check.
const USAGE_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
/// Clear the refreshing indicator if a live session doesn't answer `get_usage` within this time.
const LIVE_USAGE_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(test)]
type UsageFetcher =
    std::sync::Arc<dyn Fn(AgentKind, &str) -> anyhow::Result<crate::agent::claude::UsageSnapshot> + Send + Sync>;

/// Which sidebar entry is currently being renamed in place.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RenameTarget {
    Thread(String),
    Project(String),
}

/// Which width-hidden sidebar is currently shown as a floating overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoverOverlay {
    Sidebar,
    Status,
}

/// How the left sidebar and right status/overview column are placed at the current window width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChromeLayout {
    sidebar_docked: bool,
    sidebar_auto_hidden: bool,
    status_docked: bool,
    status_auto_hidden: bool,
}

// The top bar's floating things sit in its middle.
const _: () = assert!(HEADER_HEIGHT == FLOAT_HEIGHT + 2.0 * FLOAT_INSET);

pub const CONTEXT: &str = "Workspace";

// Window-wide commands. Their keys are in `keybindings::COMMANDS`, and settings can change them.
gpui_kit::actions!(
    workspace,
    [
        ToggleSidebar,
        ToggleStatus,
        NextProject,
        PreviousProject,
        NextCheckout,
        PreviousCheckout,
        AddProject,
        NewThread,
        NewWorktree,
        RemoveWorktree,
        OpenSwitcher,
        SearchThreads,
        OpenSettings,
        OpenGitHub,
        ProjectCommands,
        RunProject,
        CheckProject,
        CommitChanges,
        CreatePullRequest,
        OpenNotes,
        OpenUsage,
        OpenEcosystem,
        OpenMarkdown,
        OpenActivity,
        FocusAgent
    ]
);
/// The agent mark at the end of a thread's row in the sidebar.
const MARK_SIZE: f32 = 14.0;
/// An idle thread's Claude process (about 300 MB) is stopped after this long; the next
/// message resumes the session in a new one.
const IDLE_STOP: Duration = Duration::from_secs(10 * 60);
/// At most this many idle Claude processes are kept, the most recently used.
const IDLE_KEEP: usize = 3;
/// How often reminders picked on a notification are checked for being due.
const REMINDER_CHECK: Duration = Duration::from_secs(15);
/// Fallback interval for sidebar Git status checks on a lively project (changes to `.git/`
/// metadata trigger immediate debounced refreshes via inotify).
const DIRTY_CHECK: Duration = Duration::from_secs(60);
/// Fallback interval for lively projects while the system is in power-saver mode.
const DIRTY_CHECK_POWER_SAVER: Duration = Duration::from_secs(120);
/// How often a quiet project's folder is checked: one with no agent working in it that isn't
/// the project on screen in a focused window. Also the longest any project waits.
const DIRTY_CHECK_QUIET: Duration = Duration::from_secs(10 * 60);
/// Minimum interval between nudged Git status checks so bursts of `.git/` or thread events
/// coalesce into one `git status` call.
const DIRTY_NUDGE_COOLDOWN: Duration = Duration::from_secs(2);
/// Settle delay after an inotify event inside `.git/` before checking Git status.
const GIT_WATCH_COALESCE: Duration = Duration::from_millis(250);
/// A check that took a while waits this many times as long before the next, so `git status`
/// in a huge folder never uses more than about a tenth of a core.
const DIRTY_BACKOFF: u32 = 10;

/// How long after a check of a project's folder the next one waits. `lively` is a project an
/// agent works in, or the one on screen in a focused window; `took` is how long the last
/// check ran.
fn dirty_wait(lively: bool, power_saver: bool, took: Duration) -> Duration {
    if !lively {
        return DIRTY_CHECK_QUIET;
    }
    let floor = if power_saver { DIRTY_CHECK_POWER_SAVER } else { DIRTY_CHECK };
    (took * DIRTY_BACKOFF).clamp(floor, DIRTY_CHECK_QUIET)
}

/// How long a nudged project waits after its last check before running again.
fn dirty_nudge_wait(took: Duration) -> Duration {
    (took * DIRTY_BACKOFF).clamp(DIRTY_NUDGE_COOLDOWN, DIRTY_CHECK_QUIET)
}

/// When a project's folder was last checked for uncommitted changes, and how long that took.
#[derive(Clone, Copy)]
struct DirtyChecked {
    at: Instant,
    took: Duration,
}

/// An AI tool + account pair offered for "Default for new projects".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectDefaultOption {
    pub value: crate::settings::ProjectDefault,
    pub label: String,
    pub section: String,
}

/// How the workspace starts.
#[derive(Default)]
pub struct Launch {
    /// A service must not add its working directory (usually home) as a project.
    pub host: bool,
    /// Open (adding if needed) this project folder.
    pub project: Option<PathBuf>,
    /// Send this prompt in a new thread.
    pub prompt: Option<String>,
    pub model: Option<String>,
    /// Canned events for the first thread opened (`--demo`, `--replay`); nothing is saved.
    pub scripted: Option<Vec<(Duration, AgentEvent)>>,
    /// Text to type into the first terminal.
    pub type_text: Option<String>,
    pub paths: Option<Paths>,
    /// Home directory override (tests use a temp folder so real `~/.claude*` is untouched).
    pub home: Option<PathBuf>,
    /// The shell terminals run; the login shell when `None` (tests use `/bin/sh`).
    pub shell: Option<alacritty_terminal::tty::Shell>,
    /// Don't call Claude for change summaries or the model list, or read tracked pull requests
    /// from their hosts (tests).
    pub no_summaries: bool,
    /// Open the review of the project's changes at launch (test hook).
    pub review: bool,
    /// Open the project's GitHub tab at launch (test hook).
    pub github: bool,
    /// Open the project's notes at launch (test hook).
    pub notes: bool,
    /// Open the usage history at launch (test hook).
    pub usage: bool,
    /// Open the project's ecosystem at launch (test hook).
    pub ecosystem: bool,
}

/// A model list TJ reads from an agent's CLI.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ModelList {
    /// Per account, by its id.
    Claude(String),
    Codex,
    Antigravity,
}

/// Which optional external agent executables are installed on this machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InstalledTools {
    /// `codex-acp` on `PATH`: required for interactive Codex threads and ACP model/usage queries.
    pub codex_acp: bool,
    /// `codex` CLI on `PATH` or `CODEX_PATH`: enough for Council, helpers, and `codex login`.
    pub codex_cli: bool,
    /// `agy` on `PATH`: enables Antigravity threads, Council, and helpers.
    pub agy: bool,
}

impl InstalledTools {
    pub(crate) fn detect() -> Self {
        Self {
            codex_acp: crate::agent::acp::on_path("codex-acp"),
            codex_cli: crate::agent::acp::codex_cli_available(),
            agy: crate::agent::acp::on_path("agy"),
        }
    }

    /// Agents that can run full interactive threads in TJ.
    pub(crate) fn thread_agents(self) -> Vec<AgentKind> {
        let mut agents = vec![AgentKind::Claude];
        if self.codex_acp {
            agents.push(AgentKind::Codex);
        }
        if self.agy {
            agents.push(AgentKind::Antigravity);
        }
        agents
    }

    /// Agents that can run as Council members (`codex exec` needs only `codex` CLI).
    pub(crate) fn council_agents(self) -> Vec<AgentKind> {
        let mut agents = vec![AgentKind::Claude];
        if self.codex_acp || self.codex_cli {
            agents.push(AgentKind::Codex);
        }
        if self.agy {
            agents.push(AgentKind::Antigravity);
        }
        agents
    }

    /// Non-Claude tools shown on Settings -> Accounts under "OTHER AI TOOLS".
    pub(crate) fn account_tools(self) -> Vec<AgentKind> {
        let mut agents = Vec::new();
        if self.codex_acp || self.codex_cli {
            agents.push(AgentKind::Codex);
        }
        if self.agy {
            agents.push(AgentKind::Antigravity);
        }
        agents
    }

    /// Whether `codex` CLI is installed without `codex-acp` (Council & helpers work; threads need the adapter).
    pub(crate) fn codex_adapter_missing(self) -> bool {
        self.codex_cli && !self.codex_acp
    }
}

pub struct Workspace {
    paths: Paths,
    home: PathBuf,
    accounts: Accounts,
    state: State,
    threads: HashMap<String, Entity<ThreadView>>,
    /// Per project: its panes of the agent, terminals and the review.
    panes: HashMap<String, Entity<Panes>>,
    /// Per project: its agent, shown in the agent tab.
    agents: HashMap<String, Entity<AgentSlot>>,
    /// Per project: the review of its changes, shown in a tab.
    reviews: HashMap<String, Entity<ReviewView>>,
    /// Per project: its GitHub page, shown in a tab.
    githubs: HashMap<String, Entity<GitHubView>>,
    /// Every project's notes, kept in step with their files.
    notes: Entity<NotesStore>,
    /// Per project: its notes, shown in a tab.
    notes_views: HashMap<String, Entity<NotesView>>,
    /// Per project: its tracked pull requests, shown in a tab.
    prs_views: HashMap<String, Entity<PrsView>>,
    /// Projects grouped into one product, kept in step with their files.
    ecosystems: Entity<crate::ecosystem::EcosystemStore>,
    /// Per ecosystem: its page, shown in a tab of its projects.
    ecosystem_views: HashMap<String, Entity<crate::ecosystem_view::EcosystemView>>,
    /// Per project in an ecosystem: which one.
    ecosystem_of: HashMap<String, String>,
    /// Per pull request ("<project id>#<number>"): its files with their summaries, for the
    /// review modal, kept so summaries survive closing it.
    pr_changes: HashMap<String, Entity<ProjectChanges>>,
    /// The thread the header follows (the one last shown or focused).
    active: Option<String>,
    shell: Option<alacritty_terminal::tty::Shell>,
    model: Option<String>,
    scripted: Option<Vec<(Duration, AgentEvent)>>,
    type_text: Option<String>,
    /// Shown above the thread when something about the setup is wrong.
    problem: Option<SharedString>,
    /// Per project: its uncommitted changes, kept fresh.
    changes: HashMap<String, Entity<ProjectChanges>>,
    checkouts: HashMap<PathBuf, Vec<Checkout>>,
    /// Most recently visited checkout last, independent of sidebar order and Git discovery.
    visited_checkouts: Vec<PathBuf>,
    dirty_checking: bool,
    /// Each project's last check, which sets when its next one is due.
    dirty_checked: HashMap<String, DirtyChecked>,
    /// Projects where something just happened (a turn ended, say): their next check comes as
    /// soon as a lively project's would.
    dirty_nudged: HashSet<String>,
    /// Per account: the models `claude` offers it (loaded once, in the background).
    models: HashMap<String, Vec<crate::agent::ModelChoice>>,
    councils: HashMap<(String, crate::council::Kind), Entity<council_view::Council>>,
    /// The models `agy models` lists, for the Models tab (empty without `agy`).
    agy_models: Option<Vec<crate::agent::ModelChoice>>,
    codex_models_requested: bool,
    /// Models loaded from the `codex` CLI's local cache (or a default entry when no cache exists).
    codex_cli_models: Option<Vec<crate::agent::ModelChoice>>,
    installed_tools: InstalledTools,
    /// Probing installed tools on disk. Swapped out in tests.
    detect_tools: fn() -> InstalledTools,
    models_loading: HashSet<ModelList>,
    /// Lists read from a CLI that has changed since. They stay in use until read again.
    models_stale: HashSet<ModelList>,
    /// The agents' CLIs as last seen, to notice an update.
    harnesses: crate::harness::Harnesses,
    harnesses_checking: bool,
    /// When every model list was last marked for reading again.
    models_refreshed: std::time::SystemTime,
    prices_loading: bool,
    /// A CLI changed and the prices haven't been read since.
    prices_stale: bool,
    _harness_check: Option<Task<()>>,
    /// Per account and project folder: the slash commands `claude` accepts there (loaded once,
    /// in the background; a project's own commands and skills are part of it).
    commands: HashMap<(String, PathBuf), Vec<crate::agent::SlashCommand>>,
    commands_loading: std::collections::HashSet<(String, PathBuf)>,
    /// When an automatic background usage probe last failed, by usage key, for backoff.
    usage_failed: HashMap<String, Instant>,
    no_summaries: bool,
    /// The sidebar entry (thread or project) being renamed in place, and its editor.
    renaming: Option<(RenameTarget, Entity<InputState>)>,
    /// Projects whose archived threads are listed.
    show_archived: std::collections::HashSet<String>,
    /// Per project: the icon found in its folder, once looked for (`None` inside: there isn't one).
    found_icons: HashMap<String, Option<PathBuf>>,
    /// The settings modal, while it's open.
    settings_view: Option<WeakEntity<crate::settings_view::SettingsView>>,
    /// Which width-hidden sidebar is currently floating over the content.
    hover_overlay: Option<HoverOverlay>,
    /// Which header trigger chip currently has the pointer over it.
    hovered_trigger: Option<HoverOverlay>,
    /// Which floating sidebar overlay currently has the pointer over it.
    hovered_panel: Option<HoverOverlay>,
    /// Grace timer after leaving a hover trigger chip before closing its overlay.
    hover_close_task: Option<Task<()>>,
    /// A context menu opened from the sidebar, keeping a hover overlay open while it's up.
    sidebar_menu: Option<Subscription>,
    /// Tracks the projects list in the sidebar so switching projects scrolls the active one into view.
    sidebar_scroll: ScrollHandle,
    /// The window has the keyboard, so a thread on screen is being looked at.
    window_active: bool,
    /// Looks at the watched pull requests, while there are any.
    _watching: Option<Task<()>>,
    mobile_events: HashMap<String, (AttentionKind, String)>,
    /// Whether the platform window is currently set to transparent (tracks `Settings::draws_transparent`, so power-saver turns it opaque).
    window_transparent: bool,
    _subscriptions: Vec<Subscription>,
    /// Checks every minute for Claude processes idle long enough to stop.
    _idle_check: Option<Task<()>>,
    /// Fallback timer for uncommitted changes when worktree edits don't touch `.git/`.
    _dirty_check: Option<Task<()>>,
    /// One-shot retry when a nudged project was held back by `DIRTY_NUDGE_COOLDOWN`.
    _dirty_nudge_retry: Option<Task<()>>,
    /// Non-recursive inotify watcher on each project's `.git/` metadata directories.
    git_watch: Option<GitWatch>,
    /// Shows reminders picked on notifications when they're due.
    _reminder_check: Option<Task<()>>,
    /// Watches the project files for changes from other machines, and takes them in.
    _projects_watch: Option<(notify::RecommendedWatcher, Task<()>)>,
    /// Periodic check for new commits on TJ's GitHub `main` branch.
    _update_check: Option<Task<()>>,
    /// New commits available on TJ's GitHub `main` branch, when the periodic check finds any.
    available_update: Option<crate::update::Update>,
    /// Commit SHA already installed via the update modal in this session, so the button stays
    /// hidden for that commit until an even newer one lands on GitHub.
    installed_update_sha: Option<String>,
    /// Override the command the update modal runs (tests).
    #[cfg(test)]
    update_shell_override: Option<alacritty_terminal::tty::Shell>,
    /// Override background usage fetching (tests).
    #[cfg(test)]
    usage_fetcher: Option<UsageFetcher>,
}

impl Workspace {
    pub fn new(launch: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let paths = launch.paths.unwrap_or_else(Paths::from_env);
        let home = launch.home.unwrap_or_else(store::home_dir);
        let mut problem = None;
        let (mut accounts, accounts_loaded_ok) = match Accounts::load_or_create(&paths, &home) {
            Ok(accounts) => (accounts, true),
            Err(err) => {
                problem = Some(format!("Accounts file problem, using detected accounts instead: {err:#}").into());
                (Accounts::detect(&home), false)
            }
        };
        if crate::accounts::auto_pin_clean_identities(&mut accounts, &home) && accounts_loaded_ok {
            let _ = accounts.save(&paths);
        }
        let audit = crate::accounts::audit_claude_accounts(&accounts, &home);
        cx.set_global(crate::accounts::AccountGuard {
            claude: audit,
            accounts: Some(accounts.clone()),
            home: Some(home.clone()),
        });
        cx.set_global(account_dirs(&accounts, &home, !launch.no_summaries));
        let mut state = State::load(&paths).unwrap_or_else(|err| {
            // An unreadable `state.json` from an earlier version: keep it where the user can get
            // it back, and go on with the projects in the new layout.
            problem = Some(
                match State::set_aside(&paths) {
                    Some(kept) => {
                        format!("Could not read saved projects ({err:#}); the old file is kept as {}", kept.display())
                    }
                    None => format!("Could not read saved projects: {err:#}"),
                }
                .into(),
            );
            State::load(&paths).unwrap_or_default()
        });
        if let Some(last) = state.take_problems().pop() {
            problem.get_or_insert(last.into());
        }
        // The last usage and context windows heard, so the status column has numbers at once.
        crate::usage::Usage::load(cx, paths.usage_file());
        for account in &accounts.accounts {
            if let Some(plan) = account.expected.as_ref().and_then(|id| id.plan.as_deref()) {
                crate::usage::Usage::discard_mismatched_plan(cx, &account.id, plan);
            }
        }

        let catch_up = !launch.no_summaries && launch.scripted.is_none();
        crate::usage_view::init(paths.clone(), home.clone(), catch_up, cx);
        let notes = cx.new(|cx| NotesStore::new(&paths.data_dir, cx));
        // The sidebar's note counts follow the files.
        let notes_observer = cx.observe(&notes, |_, _, cx| cx.notify());
        let ecosystems = cx.new(|cx| crate::ecosystem::EcosystemStore::new(&paths.data_dir, cx));
        let ecosystems_observer = cx.observe(&ecosystems, |this: &mut Self, _, cx| this.sync_ecosystems(cx));
        let mut this = Self {
            paths,
            home,
            accounts,
            state,
            threads: HashMap::new(),
            panes: HashMap::new(),
            agents: HashMap::new(),
            reviews: HashMap::new(),
            githubs: HashMap::new(),
            notes,
            notes_views: HashMap::new(),
            prs_views: HashMap::new(),
            ecosystems,
            ecosystem_views: HashMap::new(),
            ecosystem_of: HashMap::new(),
            pr_changes: HashMap::new(),
            active: None,
            shell: launch.shell,
            model: launch.model,
            scripted: launch.scripted,
            type_text: launch.type_text,
            problem,
            changes: HashMap::new(),
            checkouts: HashMap::new(),
            visited_checkouts: Vec::new(),
            dirty_checking: false,
            dirty_checked: HashMap::new(),
            dirty_nudged: HashSet::new(),
            models: HashMap::new(),
            councils: HashMap::new(),
            agy_models: None,
            codex_models_requested: false,
            codex_cli_models: None,
            installed_tools: InstalledTools::detect(),
            detect_tools: InstalledTools::detect,
            models_loading: Default::default(),
            models_stale: Default::default(),
            harnesses: Default::default(),
            harnesses_checking: false,
            models_refreshed: std::time::SystemTime::now(),
            prices_loading: false,
            prices_stale: false,
            _harness_check: None,
            commands: Default::default(),
            commands_loading: Default::default(),
            usage_failed: HashMap::new(),
            renaming: None,
            show_archived: Default::default(),
            found_icons: HashMap::new(),
            no_summaries: launch.no_summaries,
            settings_view: None,
            hover_overlay: None,
            hovered_trigger: None,
            hovered_panel: None,
            hover_close_task: None,
            sidebar_menu: None,
            sidebar_scroll: ScrollHandle::new(),
            _watching: None,
            mobile_events: HashMap::new(),
            window_active: window.is_window_active(),
            window_transparent: cx
                .try_global::<Settings>()
                .is_some_and(|s| s.draws_transparent(crate::power_profile::power_saver(cx))),
            _subscriptions: vec![notes_observer, ecosystems_observer],
            _idle_check: None,
            _dirty_check: None,
            _dirty_nudge_retry: None,
            git_watch: None,
            _reminder_check: None,
            _projects_watch: None,
            _update_check: None,
            available_update: None,
            installed_update_sha: None,
            #[cfg(test)]
            update_shell_override: None,
            #[cfg(test)]
            usage_fetcher: None,
        };
        this._harness_check = Some(cx.spawn(async move |this, cx| {
            loop {
                let checked = this.update(cx, |w: &mut Workspace, cx| {
                    if w.window_active || !crate::power_profile::power_saver(cx) {
                        w.check_harnesses(cx);
                    }
                });
                if checked.is_err() {
                    break;
                }
                cx.background_executor().timer(crate::harness::CHECK_EVERY).await;
            }
        }));
        this._idle_check = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                if this
                    .update(cx, |w: &mut Workspace, cx| {
                        w.stop_idle_processes(cx);
                        if w.window_active {
                            w.maybe_refresh_active_usage(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));

        // Open the requested folder, or the current one when there are no projects yet.
        let folder =
            launch.project.or_else(|| (!launch.host && this.state.projects.is_empty()).then(thread::default_cwd));
        let opened_project = folder.map(|folder| this.add_project_with_defaults(&folder, cx));
        if let Some(id) = &opened_project {
            this.bring_back_notes(id, cx);
        }

        this.sync_ecosystems(cx);

        // A prompt or a canned session gets a fresh thread; otherwise reopen where the user was.
        let wants_new = this.scripted.is_some() || launch.prompt.is_some();
        let remembered = this.state.selected_thread.clone().filter(|id| this.state.thread(id).is_some());
        let project = opened_project
            .or_else(|| remembered.as_ref().and_then(|id| this.state.thread(id)).map(|(p, _)| p.id.clone()))
            .or_else(|| this.state.projects.first().map(|p| p.id.clone()));
        let thread_id = match project {
            Some(project) if wants_new => this.state.new_thread(&project),
            Some(project) => remembered
                .filter(|id| this.state.thread(id).is_some_and(|(p, _)| p.id == project))
                .or_else(|| this.state.project(&project).and_then(|p| p.threads.first().map(|t| t.id.clone())))
                .or_else(|| this.state.new_thread(&project)),
            None => None,
        };
        if let Some(id) = thread_id {
            this.open_thread(&id, window, cx);
            if let (Some(prompt), Some(thread)) = (launch.prompt, this.active_thread()) {
                thread.update(cx, |t, cx| t.send(&prompt, cx));
            }
        }
        if launch.review {
            this.open_review(None, window, cx);
        }
        if launch.github {
            this.open_github(window, cx);
        }
        if launch.notes {
            this.open_notes(window, cx);
        }
        if launch.usage {
            // The window's dialogs aren't there until its root is.
            cx.defer_in(window, |this, window, cx| this.open_usage(window, cx));
        }
        if launch.ecosystem {
            this.open_ecosystem_here(window, cx);
        }

        this.find_icons(cx);
        this.watch_git_repos(cx);
        this._dirty_check = Some(cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |w: &mut Workspace, cx| w.check_dirty(cx)).is_err() {
                    break;
                }
                let wait = cx.update(|cx| {
                    if crate::power_profile::power_saver(cx) { DIRTY_CHECK_POWER_SAVER } else { DIRTY_CHECK }
                });
                cx.background_executor().timer(wait).await;
            }
        }));
        this.watch_attention(window, cx);
        this.start_watching(window, cx);
        this.watch_projects(window, cx);
        if !this.no_summaries {
            this.start_update_check(cx);
        }
        // Save each terminal's current directory when the window closes.
        let workspace = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = workspace.update(cx, |w, cx| w.save_layouts(cx));
            true
        });
        this.save();
        this
    }

    /// Fold the sidebar away, or bring it back. Remembered across restarts. When the sidebar is
    /// already hidden due to window width, the shortcut peeks at or closes its floating overlay
    /// without changing the saved preference.
    fn toggle_sidebar(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.chrome_layout(window, cx).sidebar_auto_hidden {
            self.hover_close_task = None;
            self.hover_overlay =
                if self.hover_overlay == Some(HoverOverlay::Sidebar) { None } else { Some(HoverOverlay::Sidebar) };
            cx.notify();
            return;
        }
        self.state.sidebar_collapsed = !self.state.sidebar_collapsed;
        self.save();
        if !self.state.sidebar_collapsed && self.chrome_layout(window, cx).sidebar_auto_hidden {
            self.hover_close_task = None;
            self.hover_overlay = Some(HoverOverlay::Sidebar);
        }
        cx.notify();
    }

    /// Show the thread's status column, or fold it away. Only while the status column has
    /// something to show. Remembered across restarts. When the status column is already hidden
    /// due to window width, the shortcut peeks at or closes its floating overlay without changing
    /// the saved preference.
    fn toggle_status(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.has_status(cx) {
            return;
        }
        let layout = self.chrome_layout(window, cx);
        if layout.status_auto_hidden {
            self.hover_close_task = None;
            self.hover_overlay =
                if self.hover_overlay == Some(HoverOverlay::Status) { None } else { Some(HoverOverlay::Status) };
            cx.notify();
            return;
        }
        if layout.status_docked {
            self.state.status_choice = Some(false);
        } else {
            self.state.status_choice = None;
            if self.chrome_layout(window, cx).status_auto_hidden {
                self.hover_close_task = None;
                self.hover_overlay = Some(HoverOverlay::Status);
            }
        }
        self.save();
        cx.notify();
    }

    fn save(&mut self) {
        if let Err(err) = self.state.save(&self.paths) {
            self.problem = Some(format!("Could not save projects: {err:#}").into());
        }
    }

    fn active_thread(&self) -> Option<Entity<ThreadView>> {
        self.active.as_ref().and_then(|id| self.threads.get(id)).cloned()
    }

    fn active_project(&self) -> Option<&store::Project> {
        self.active.as_ref().and_then(|id| self.state.thread(id)).map(|(project, _)| project)
    }

    /// The active project's agent, which builds the status column.
    fn active_agent(&self) -> Option<Entity<AgentSlot>> {
        self.active_project().and_then(|p| self.agents.get(&p.id)).cloned()
    }

    /// Whether the status column has something to show for the active thread.
    fn has_status(&self, cx: &App) -> bool {
        self.active_agent().is_some_and(|a| a.read(cx).has_status())
    }

    /// Where each sidebar sits at the window's current width. The content keeps at least
    /// [`CONTENT_MIN_WIDTH`]; when the window narrows past that, the left projects/threads
    /// sidebar hides first and the right status/overview column hides second.
    fn chrome_layout(&self, window: &Window, cx: &App) -> ChromeLayout {
        let width = window.viewport_size().width;
        let wants_status = self.has_status(cx) && self.state.status_choice != Some(false);
        let status_fits = width >= px(CONTENT_MIN_WIDTH + crate::agent_slot::STATUS_WIDTH);
        let status_docked = wants_status && status_fits;
        let status_auto_hidden = wants_status && !status_fits;

        let wants_sidebar = !self.state.sidebar_collapsed;
        let status_space = if status_docked { crate::agent_slot::STATUS_WIDTH } else { 0.0 };
        let sidebar_fits = !status_auto_hidden && width >= px(CONTENT_MIN_WIDTH + SIDEBAR_WIDTH + status_space);
        let sidebar_docked = wants_sidebar && sidebar_fits;
        let sidebar_auto_hidden = wants_sidebar && !sidebar_fits;

        ChromeLayout { sidebar_docked, sidebar_auto_hidden, status_docked, status_auto_hidden }
    }

    fn overlay_pinned(&self, side: HoverOverlay) -> bool {
        side == HoverOverlay::Sidebar && (self.renaming.is_some() || self.sidebar_menu.is_some())
    }

    fn close_hover_overlay(&mut self, cx: &mut Context<Self>) {
        self.hover_close_task = None;
        self.hovered_panel = None;
        if self.hover_overlay.take().is_some() {
            cx.notify();
        }
    }

    fn on_trigger_hover(&mut self, side: HoverOverlay, hovered: bool, window: &Window, cx: &mut Context<Self>) {
        let layout = self.chrome_layout(window, cx);
        let auto_hidden = match side {
            HoverOverlay::Sidebar => layout.sidebar_auto_hidden,
            HoverOverlay::Status => layout.status_auto_hidden,
        };
        if hovered {
            self.hovered_trigger = Some(side);
            if auto_hidden {
                self.hover_close_task = None;
                if self.hover_overlay != Some(side) {
                    self.hover_overlay = Some(side);
                    cx.notify();
                }
            }
        } else {
            if self.hovered_trigger == Some(side) {
                self.hovered_trigger = None;
            }
            if self.hover_overlay == Some(side) {
                self.schedule_trigger_leave_close(side, cx);
            }
        }
    }

    fn on_overlay_hover(&mut self, side: HoverOverlay, hovered: bool, window: &mut Window, cx: &mut Context<Self>) {
        if hovered {
            self.hovered_panel = Some(side);
            self.hover_close_task = None;
        } else {
            if self.hovered_panel == Some(side) {
                self.hovered_panel = None;
            }
            if self.hover_overlay == Some(side) {
                // Defer past the current mouse dispatch so moving straight from the panel back
                // onto the trigger button doesn't flicker closed.
                let workspace = cx.entity().downgrade();
                window.defer(cx, move |_, cx| {
                    let _ = workspace.update(cx, |this, cx| {
                        if this.hover_overlay == Some(side)
                            && this.hovered_panel != Some(side)
                            && this.hovered_trigger != Some(side)
                            && !this.overlay_pinned(side)
                        {
                            this.close_hover_overlay(cx);
                        }
                    });
                });
            }
        }
    }

    fn schedule_trigger_leave_close(&mut self, side: HoverOverlay, cx: &mut Context<Self>) {
        self.hover_close_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_TRIGGER_GRACE).await;
            let _ = this.update(cx, |this, cx| {
                this.hover_close_task = None;
                if this.hover_overlay == Some(side)
                    && this.hovered_trigger != Some(side)
                    && this.hovered_panel != Some(side)
                    && !this.overlay_pinned(side)
                {
                    this.close_hover_overlay(cx);
                }
            });
        }));
    }

    fn watch_sidebar_menu(&mut self, menu: &Entity<PopupMenu>, window: &mut Window, cx: &mut Context<Self>) {
        let sub = cx.subscribe_in(menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.sidebar_menu = None;
            if this.hover_overlay == Some(HoverOverlay::Sidebar)
                && this.hovered_panel != Some(HoverOverlay::Sidebar)
                && this.hovered_trigger != Some(HoverOverlay::Sidebar)
                && !this.overlay_pinned(HoverOverlay::Sidebar)
            {
                this.schedule_trigger_leave_close(HoverOverlay::Sidebar, cx);
            }
        });
        self.sidebar_menu = Some(sub);
    }

    // ---------- threads ----------

    fn thread_config(&mut self, thread_id: &str, cx: &mut Context<Self>) -> Option<(ThreadSetup, Backend)> {
        let (project, meta) = self.state.thread(thread_id)?;
        let account = self.accounts.resolve(meta.account.as_deref(), project.account.as_deref()).clone();
        let project_path = project.path.clone();
        let agent = meta.agent;
        let claude = agent == AgentKind::Claude;
        // A Claude session lives in its account's config directory; resume it only there.
        let session_id =
            meta.session_id.clone().filter(|_| !claude || meta.session_account.as_deref() == Some(&account.id));
        let mode = meta.mode.or(project.mode).unwrap_or_default();
        // The thread's own model and effort, else the project's, else `--model` / defaults.
        // The project's and `--model` name Claude models, so other agents only have their own.
        let (model_choice, effort) = if claude {
            (
                meta.model.clone().or(project.model.clone()).or(self.model.clone()),
                meta.effort.clone().or(project.effort.clone()),
            )
        } else {
            (meta.model.clone(), meta.effort.clone())
        };
        let setup = ThreadSetup {
            handoff_from: meta.handoff_from,
            model_choice: model_choice.clone(),
            effort: effort.clone(),
            title: meta.title.clone(),
            named: meta.named,
            session_id,
            resume_at: meta.resume_at.clone(),
            account_id: account.id.clone(),
            account_name: account.name.clone(),
            transcript: self.scripted.is_none().then(|| self.paths.transcript(&meta.id)),
        };
        let eighty_twenty = cx.try_global::<crate::settings::Settings>().is_none_or(|s| s.eighty_twenty);
        let notes = std::env::current_exe().ok().map(|binary| {
            Box::new(crate::agent::claude::NotesServer {
                binary,
                context: crate::notes_mcp::Context {
                    file: crate::notes::notes_file(&self.paths.data_dir, &project.id),
                    project_dir: project.path.clone(),
                    project_name: project.name.clone(),
                    thread: Some(meta.id.clone()),
                    transcript: Some(self.paths.transcript(&meta.id)),
                },
            })
        });
        let backend = match self.scripted.take() {
            Some(events) => Backend::Scripted(events),
            None if matches!(agent, AgentKind::Codex | AgentKind::Antigravity) => Backend::Acp(AcpOptions {
                model: model_choice,
                effort,
                permission_mode: mode,
                eighty_twenty,
                notes,
                ..if agent == AgentKind::Codex {
                    AcpOptions::codex(project.path.clone())
                } else {
                    AcpOptions::antigravity(project.path.clone())
                }
            }),
            None => Backend::Claude(SessionOptions {
                cwd: project.path.clone(),
                config_dir: account.config_path(&self.home),
                model: model_choice,
                effort,
                permission_mode: mode,
                eighty_twenty,
                notes,
                ..Default::default()
            }),
        };
        if agent == AgentKind::Codex {
            self.load_codex_models(&project_path, cx);
        } else if agent == AgentKind::Antigravity {
            self.load_agy_models(cx);
        } else if claude {
            self.load_models(&account.id, cx);
            self.load_commands(&account.id, &project_path, cx);
        }
        Some((setup, backend))
    }

    /// The thread's view, created (and its transcript replayed) on first use.
    fn ensure_thread(
        &mut self,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ThreadView>> {
        if !self.threads.contains_key(thread_id) {
            let (setup, backend) = self.thread_config(thread_id, cx)?;
            let owner = cx.entity().downgrade();
            let thread = cx.new(|cx| {
                let mut thread = ThreadView::open(setup, backend, window, cx);
                thread.workspace = Some((owner, thread_id.to_owned()));
                thread
            });
            let id = thread_id.to_string();
            self._subscriptions.push(cx.subscribe(&thread, move |this, _, _: &ThreadChanged, cx| {
                this.sync_thread(&id, cx);
                this.keep_listed_models(&id, cx);
                // A turn that just ended may put one idle process over the limit.
                this.stop_idle_processes(cx);
                if let Some(changes) = this.state.thread(&id).and_then(|(p, _)| this.changes.get(&p.id)).cloned() {
                    changes.update(cx, |c, cx| c.refresh(cx));
                }
                if let Some(project) = this.state.thread(&id).map(|(p, _)| p.id.clone()) {
                    this.dirty_nudged.insert(project);
                }
                this.check_dirty(cx);
                cx.notify();
            }));
            let id = thread_id.to_string();
            self._subscriptions
                .push(cx.subscribe(&thread, move |this, _, event: &ThreadNeedsYou, cx| this.needs_you(&id, event, cx)));
            let id = thread_id.to_string();
            self._subscriptions.push(
                cx.subscribe(&thread, move |this, _, event: &ThreadOpenedPrs, cx| this.track_prs(&id, event, cx)),
            );
            let id = thread_id.to_string();
            self._subscriptions.push(cx.subscribe(&thread, move |this, _, _: &ThreadSent, cx| {
                this.mobile_events.remove(&id);
                this.state.touch_thread(&id);
                this.save();
                cx.notify();
            }));
            let id = thread_id.to_string();
            self._subscriptions.push(cx.subscribe_in(
                &thread,
                window,
                move |this, _, action: &ThreadAction, window, cx| {
                    // The thread whose menu was used becomes the one the actions apply to.
                    this.active = Some(id.clone());
                    match action {
                        ThreadAction::SwitchAccount(account) => this.switch_account(account, cx),
                        ThreadAction::ContinueWith(agent) => this.continue_with(&id, *agent, cx),
                        ThreadAction::SwitchAgent(agent) => this.switch_agent(&id, *agent, window, cx),
                        ThreadAction::MakeAgentDefault => this.make_project_default_agent(cx),
                        ThreadAction::MakeAccountDefault => this.make_project_default_account(cx),
                        ThreadAction::MakeModeDefault => this.make_project_default_mode(cx),
                        ThreadAction::MakeModelDefault => this.make_project_default_model(cx),
                        ThreadAction::LogIn => this.log_in(window, cx),
                        ThreadAction::OpenAccounts => {
                            this.open_settings_tab(crate::settings_view::SettingsTab::Accounts, window, cx)
                        }
                        ThreadAction::RunInTerminal(command) => this.run_in_terminal(command, window, cx),
                        ThreadAction::Council(kind, prompt) => this.open_council(&id, *kind, prompt, window, cx),
                        ThreadAction::Resume => this.open_resume(&id, window, cx),
                        ThreadAction::Watch(target) => this.watch(&id, target.clone(), window, cx),
                        ThreadAction::Rewind(message) => this.open_rewind(&id, *message, window, cx),
                        ThreadAction::TurnChanges(message) => this.show_turn_changes(&id, *message, window, cx),
                    }
                },
            ));
            self.threads.insert(thread_id.to_string(), thread);
            self.show_watch(thread_id, cx);
            self.refresh_menus(cx);
        }
        self.threads.get(thread_id).cloned()
    }

    /// Look, in the background, for agent CLIs that were updated while TJ runs.
    fn check_harnesses(&mut self, cx: &mut Context<Self>) {
        if self.no_summaries || std::mem::replace(&mut self.harnesses_checking, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async { crate::harness::Harnesses::detect() }).await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                this.harnesses_checking = false;
                this.harnesses_found(found, cx);
            });
        })
        .detach();
    }

    /// Read the model lists again of agents whose CLI changed, and the prices with them.
    fn harnesses_found(&mut self, found: crate::harness::Harnesses, cx: &mut Context<Self>) {
        let mut changed = self.harnesses.update(found);
        self.prices_stale |= !changed.is_empty();
        if self.models_refreshed.elapsed().is_ok_and(|age| age >= crate::harness::REFRESH_EVERY) {
            self.models_refreshed = std::time::SystemTime::now();
            changed = vec![AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity];
        }
        for agent in changed {
            self.mark_models_stale(agent);
        }
        self.reload_stale_models(cx);
        self.load_prices(cx);
    }

    /// Have an agent's lists read again. One never asked for needs no mark: it's read when needed.
    fn mark_models_stale(&mut self, agent: AgentKind) {
        let lists: Vec<ModelList> = match agent {
            AgentKind::Claude => {
                let loading = self.models_loading.iter().filter(|l| matches!(l, ModelList::Claude(_))).cloned();
                self.models.keys().cloned().map(ModelList::Claude).chain(loading).collect()
            }
            AgentKind::Codex if self.codex_models_requested => vec![ModelList::Codex],
            AgentKind::Antigravity
                if self.agy_models.is_some() || self.models_loading.contains(&ModelList::Antigravity) =>
            {
                vec![ModelList::Antigravity]
            }
            _ => Vec::new(),
        };
        self.models_stale.extend(lists);
    }

    /// Also retries, at the next check, a list that couldn't be read.
    fn reload_stale_models(&mut self, cx: &mut Context<Self>) {
        for list in self.models_stale.clone() {
            self.load_list(&list, cx);
        }
    }

    fn load_list(&mut self, list: &ModelList, cx: &mut Context<Self>) {
        match list {
            ModelList::Claude(id) if self.accounts.get(id).is_some() => self.load_models(id, cx),
            // The account was removed.
            ModelList::Claude(_) => {
                self.models_stale.remove(list);
            }
            ModelList::Codex => {
                let cwd = self.active_project().map(|p| p.path.clone()).unwrap_or_else(std::env::temp_dir);
                self.load_codex_models(&cwd, cx);
            }
            ModelList::Antigravity => self.load_agy_models(cx),
        }
    }

    /// Whether to read a list now: it's missing or stale, and isn't being read already.
    fn start_loading(&mut self, list: &ModelList, loaded: bool) -> bool {
        if (loaded && !self.models_stale.contains(list)) || !self.models_loading.insert(list.clone()) {
            return false;
        }
        self.models_stale.remove(list);
        true
    }

    /// A list was read, or couldn't be. If its CLI changed meanwhile it's read once more; after a
    /// failure an older list stays, marked for the next check.
    fn finish_loading(&mut self, list: &ModelList, ok: bool, loaded: bool, cx: &mut Context<Self>) {
        self.models_loading.remove(list);
        if !ok && loaded {
            self.models_stale.insert(list.clone());
        } else if self.models_stale.contains(list) {
            self.load_list(list, cx);
        }
    }

    /// Use the saved model prices, and read them again when an agent's CLI changed or they're old.
    fn load_prices(&mut self, cx: &mut Context<Self>) {
        use crate::agent::pricing;
        if self.no_summaries || std::mem::replace(&mut self.prices_loading, true) {
            return;
        }
        let updated = std::mem::take(&mut self.prices_stale);
        cx.spawn(async move |this, cx| {
            let read = async move {
                match pricing::load_saved(crate::harness::REFRESH_EVERY) || updated {
                    true => pricing::refresh(),
                    false => Ok(()),
                }
            };
            let result = cx.background_executor().spawn(read).await;
            let _ = this.update(cx, |this: &mut Workspace, _| {
                this.prices_loading = false;
                // Without a connection, say: tried again at the next check.
                if let Err(err) = result {
                    this.prices_stale |= updated;
                    eprintln!("tj: could not read model prices: {err:#}");
                }
            });
        })
        .detach();
    }

    /// Ask `claude`, in the background, which models an account offers: once, and again after
    /// an update.
    fn load_models(&mut self, account_id: &str, cx: &mut Context<Self>) {
        if self.no_summaries
            || crate::accounts::blocked_reason(cx, AgentKind::Claude).is_some()
            || !self.start_loading(&ModelList::Claude(account_id.to_string()), self.models.contains_key(account_id))
        {
            return;
        }
        let config_dir = self.accounts.get(account_id).and_then(|a| a.config_path(&self.home));
        let id = account_id.to_string();
        cx.spawn(async move |this, cx| {
            let models = cx
                .background_executor()
                .spawn(async move { crate::agent::claude::list_models(config_dir.as_deref()) })
                .await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                let ok = models.is_ok();
                match models {
                    Ok(models) => {
                        this.models.insert(id.clone(), models);
                        this.refresh_menus(cx);
                        cx.notify();
                    }
                    // The list before it, or the fallback, stays; the session itself still works.
                    Err(err) => eprintln!("tj: could not list models: {err:#}"),
                }
                let loaded = this.models.contains_key(&id);
                this.finish_loading(&ModelList::Claude(id), ok, loaded, cx);
            });
        })
        .detach();
    }

    fn load_codex_models(&mut self, cwd: &Path, cx: &mut Context<Self>) {
        if self.no_summaries {
            return;
        }
        if self.installed_tools.codex_cli {
            self.load_codex_cli_models(cx);
        }
        if !self.installed_tools.codex_acp || !self.start_loading(&ModelList::Codex, self.codex_models_requested) {
            return;
        }
        self.codex_models_requested = true;
        let cwd = cwd.to_owned();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { crate::agent::acp::codex_models(&cwd) }).await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                let ok = result.is_ok();
                match result {
                    Ok(mut models) => {
                        // Sessionless lookup omits efforts for non-default models. The CLI's own
                        // list has them for a model no session has listed yet.
                        let previous = this.state.agent_models.get(&AgentKind::Codex).into_iter().flatten();
                        let known: Vec<_> = previous.chain(this.codex_cli_models.iter().flatten()).collect();
                        for model in models.iter_mut().filter(|m| m.efforts.is_empty()) {
                            if let Some(saved) = known.iter().find(|m| m.value == model.value && !m.efforts.is_empty())
                            {
                                model.efforts.clone_from(&saved.efforts);
                            }
                        }
                        this.state.agent_models.insert(AgentKind::Codex, models);
                        this.save();
                        this.refresh_menus(cx);
                    }
                    Err(err) => {
                        this.codex_models_requested = false;
                        eprintln!("tj: could not list Codex models: {err:#}");
                    }
                }
                this.finish_loading(&ModelList::Codex, ok, true, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn load_codex_cli_models(&mut self, cx: &mut Context<Self>) {
        let mut models = crate::helper::codex_cli_models(&self.home);
        if models.is_empty() && !self.installed_tools.codex_acp {
            models.push(crate::helper::codex_cli_default_model());
        }
        let next = (!models.is_empty()).then_some(models);
        if self.codex_cli_models != next {
            // `codex` was offered other models than before, so the adapter will be too.
            if self.codex_cli_models.is_some() {
                self.mark_models_stale(AgentKind::Codex);
            }
            self.codex_cli_models = next;
            cx.notify();
        }
    }

    fn codex_helper_models(&self) -> Option<&[crate::agent::ModelChoice]> {
        if !(self.installed_tools.codex_acp || self.installed_tools.codex_cli) {
            return None;
        }
        if let Some(models) =
            self.state.agent_models.get(&AgentKind::Codex).filter(|m| m.iter().any(|c| c.value != "default"))
        {
            return Some(models.as_slice());
        }
        self.codex_cli_models.as_deref()
    }

    /// Populate the Models settings tab from installed agents.
    fn load_helper_models(&mut self, cx: &mut Context<Self>) {
        let cwd = self.active_project().map(|p| p.path.clone()).unwrap_or_else(std::env::temp_dir);
        self.load_codex_models(&cwd, cx);
        let ids: Vec<String> = self.accounts.accounts.iter().map(|a| a.id.clone()).collect();
        for id in ids {
            self.load_models(&id, cx);
        }
        self.load_agy_models(cx);
    }

    fn load_agy_models(&mut self, cx: &mut Context<Self>) {
        if self.no_summaries {
            return;
        }
        if !self.installed_tools.agy {
            self.agy_models = Some(Vec::new());
            self.models_stale.remove(&ModelList::Antigravity);
            return;
        }
        if !self.start_loading(&ModelList::Antigravity, self.agy_models.is_some()) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let models = cx.background_executor().spawn(async { crate::helper::antigravity_models() }).await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                let ok = models.is_ok();
                match models {
                    Ok(models) => this.keep_agy_models(models, cx),
                    Err(err) => eprintln!("tj: could not list Antigravity's models: {err:#}"),
                }
                let loaded = this.agy_models.is_some();
                this.finish_loading(&ModelList::Antigravity, ok, loaded, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Offer the models `agy` lists to background jobs and, by thinking level, to threads.
    fn keep_agy_models(&mut self, models: Vec<crate::agent::ModelChoice>, cx: &mut Context<Self>) {
        if !models.is_empty() {
            let known = self.state.agent_models.get(&AgentKind::Antigravity).map(Vec::as_slice).unwrap_or_default();
            let threads = crate::helper::agy_thread_models(&models, known);
            if threads != known {
                self.state.agent_models.insert(AgentKind::Antigravity, threads);
                self.save();
                self.refresh_menus(cx);
            }
        }
        self.agy_models = Some(models);
    }

    /// What a background job's menu in the Models tab offers.
    pub(crate) fn helper_options(&self) -> Vec<crate::helper::MenuOption> {
        let models = |id: &str| self.models.get(id).cloned().unwrap_or_else(crate::agent::ModelChoice::fallback);
        crate::helper::options(
            &self.account_names(),
            &self.accounts.default,
            &models,
            self.agy_models.as_deref(),
            self.codex_helper_models(),
        )
    }

    /// Each account's id and name.
    pub(crate) fn account_names(&self) -> Vec<(String, String)> {
        self.accounts.accounts.iter().map(|a| (a.id.clone(), a.name.clone())).collect()
    }

    /// Ask `claude` once, in the background, which slash commands a project offers on an account.
    fn load_commands(&mut self, account_id: &str, project: &std::path::Path, cx: &mut Context<Self>) {
        let key = (account_id.to_string(), project.to_path_buf());
        if self.no_summaries
            || crate::accounts::blocked_reason(cx, AgentKind::Claude).is_some()
            || self.commands.contains_key(&key)
            || !self.commands_loading.insert(key.clone())
        {
            return;
        }
        let config_dir = self.accounts.get(account_id).and_then(|a| a.config_path(&self.home));
        cx.spawn(async move |this, cx| {
            let dir = key.1.clone();
            let commands = cx
                .background_executor()
                .spawn(async move { crate::agent::claude::list_commands(config_dir.as_deref(), &dir) })
                .await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                this.commands_loading.remove(&key);
                match commands {
                    Ok(commands) => {
                        this.commands.insert(key, commands);
                        this.refresh_menus(cx);
                    }
                    // A running session lists them too, so the picker fills in after the first message.
                    Err(err) => eprintln!("tj: could not list slash commands: {err:#}"),
                }
            });
        })
        .detach();
    }

    fn make_project_default_model(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.active_thread() else { return };
        let (model, effort) = {
            let t = thread.read(cx);
            (t.model_choice.clone(), t.effort.clone())
        };
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        if let Some(project) = self.state.project_mut(&project_id) {
            project.model = model;
            project.effort = effort;
        }
        if let Some(id) = self.active.clone() {
            self.sync_thread(&id, cx);
        }
        self.refresh_menus(cx);
        cx.notify();
    }

    /// Tell every open thread what its account and mode menus offer (accounts, project defaults).
    fn refresh_menus(&mut self, cx: &mut Context<Self>) {
        let accounts: Vec<(String, String)> =
            self.accounts.accounts.iter().map(|a| (a.id.clone(), a.name.clone())).collect();
        for (id, thread) in &self.threads {
            let Some((project, _)) = self.state.thread(id) else { continue };
            let agent = thread.read(cx).agent_kind;
            let menus = MenuContext {
                agents: self.available_agents(),
                project_agent: project.agent.unwrap_or_default(),
                accounts: accounts.clone(),
                project_name: project.name.clone(),
                project_account: self.accounts.resolve(None, project.account.as_deref()).id.clone(),
                project_mode: project.mode.unwrap_or_default(),
                project_dir: display_path(&project.path, &self.home),
                branch: git_branch(&project.path),
                models: match agent {
                    AgentKind::Claude => self
                        .models
                        .get(&thread.read(cx).account_id)
                        .cloned()
                        .unwrap_or_else(crate::agent::ModelChoice::fallback),
                    // Listed by the thread's own session, else by the agent's last one.
                    other => thread
                        .read(cx)
                        .listed_models
                        .clone()
                        .or_else(|| self.state.agent_models.get(&other).cloned())
                        .unwrap_or_else(|| crate::agent::ModelChoice::unlisted(other)),
                },
                project_model: project.model.clone(),
                project_effort: project.effort.clone(),
                // Other agents list theirs when a session starts.
                commands: match agent {
                    AgentKind::Claude => self
                        .commands
                        .get(&(thread.read(cx).account_id.clone(), project.path.clone()))
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                },
            };
            thread.update(cx, |t, cx| {
                t.menus = menus;
                cx.notify();
            });
        }
    }

    /// Show a thread in its project's agent tab, in place of the one there.
    pub(crate) fn open_thread(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.ensure_thread(thread_id, window, cx) else { return };
        let Some(project_id) = self.state.thread(thread_id).map(|(p, _)| p.id.clone()) else { return };
        self.select_thread(&project_id, thread_id);
        if view.read(cx).council.is_none() {
            self.mark_seen(thread_id);
        }
        let start = Some((thread_id.to_string(), view.clone()));
        if let Some(panes) = self.project_panes(&project_id, start, window, cx) {
            let id = thread_id.to_string();
            panes.update(cx, |p, cx| p.show_thread(&id, view, window, cx));
        }
        self.save();
        self.sync_github_polling(cx);
        self.maybe_refresh_active_usage(cx);
        cx.notify();
    }

    /// Copy what the thread knows (title, session, account, mode) into the saved state.
    fn sync_thread(&mut self, thread_id: &str, cx: &App) {
        let Some(thread) = self.threads.get(thread_id) else { return };
        let Some((project, _)) = self.state.thread(thread_id) else { return };
        let project_account = self.accounts.resolve(None, project.account.as_deref()).id.clone();
        let project_mode = project.mode.unwrap_or_default();
        let (project_model, project_effort) = (project.model.clone(), project.effort.clone());
        let t = thread.read(cx);
        let (title, session_id, account_id, mode) =
            (t.title.clone(), t.session_id.clone(), t.account_id.clone(), t.mode);
        let (model, effort, named, agent) = (t.model_choice.clone(), t.effort.clone(), t.named, t.agent_kind);
        // The project's model and effort are Claude's; other agents' threads keep their own.
        let (project_model, project_effort) =
            if agent == AgentKind::Claude { (project_model, project_effort) } else { (None, None) };
        let Some(meta) = self.state.thread_mut(thread_id) else { return };
        meta.named = named;
        meta.agent = agent;
        meta.handoff_from = t.handoff_from;
        let changed = meta.title != title || meta.session_id != session_id;
        meta.title = title;
        meta.session_account = session_id.as_ref().map(|_| account_id.clone());
        meta.session_id = session_id;
        meta.resume_at = t.resume_at.clone();
        meta.account = (account_id != project_account).then_some(account_id);
        meta.mode = (mode != project_mode).then_some(mode);
        meta.model = model.filter(|m| Some(m) != project_model.as_ref());
        meta.effort = effort.filter(|e| Some(e) != project_effort.as_ref());
        if changed {
            meta.updated_at = store::now();
        }
        self.save();
    }

    // ---------- notifications ----------

    pub(crate) fn is_window_active(&self) -> bool {
        self.window_active
    }

    /// Follow the window's focus, answer clicks on notifications, and show reminders when due.
    fn watch_attention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            this.window_active = window.is_window_active();
            if this.window_active {
                this.recheck_accounts(cx);
                this.check_harnesses(cx);
                // Folders that turned up, and changes the watcher may have missed.
                this.pick_up_project_files(window, cx);
                if let Some(project) = this.active_project_id() {
                    this.dirty_nudged.insert(project);
                }
            }
            this.mark_shown_seen(cx);
            // Back in focus, the project on screen is lively again: bring its count up to date.
            this.check_dirty(cx);
            this.sync_github_polling(cx);
            if this.window_active {
                this.maybe_refresh_active_usage(cx);
            }
        }));
        let (workspace, handle) = (cx.entity().downgrade(), window.window_handle());
        cx.on_system_notification_response(move |response, cx| {
            let _ = handle.update(cx, |_, window, cx| {
                workspace.update(cx, |w, cx| w.notification_response(response, window, cx))
            });
        });
        self._reminder_check = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REMINDER_CHECK).await;
                if this.update(cx, |w: &mut Workspace, cx| w.show_due_reminders(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// Whether the user is looking at the thread: the window has the keyboard and the thread
    /// is in its project's agent, in the tab on show.
    fn on_screen(&self, thread_id: &str, cx: &App) -> bool {
        self.window_active
            && self.active.as_deref() == Some(thread_id)
            && self.threads.get(thread_id).is_none_or(|t| t.read(cx).council.is_none())
            && self.active_project().and_then(|p| self.panes.get(&p.id)).is_some_and(|p| p.read(cx).agent_on_show())
    }

    /// A thread asked something or finished. Unless the user is looking at it, mark it in the
    /// sidebar and say so in a notification.
    fn needs_you(&mut self, thread_id: &str, event: &ThreadNeedsYou, cx: &mut Context<Self>) {
        self.mobile_events.insert(thread_id.to_owned(), (event.kind, store::new_id()));
        if self.on_screen(thread_id, cx) {
            return;
        }
        let Some(meta) = self.state.thread_mut(thread_id) else { return };
        // Approvals often come several at once, and a failed turn is often followed by its
        // process exiting: one notification until the thread is seen.
        let again = meta.unseen.as_ref().is_some_and(|a| {
            a.kind == event.kind && a.kind != AttentionKind::Finished || a.kind.is_waiting() && event.kind.is_waiting()
        });
        meta.unseen = Some(Attention { kind: event.kind, detail: event.detail.clone(), at: store::now() });
        if !again {
            // A reminder about what it wanted before is out of date now.
            self.state.reminders.retain(|r| r.thread_id != thread_id);
            self.show_notification(thread_id, cx);
        }
        self.save();
        cx.notify();
    }

    /// The notification for what the thread wants, if it still hasn't been seen.
    fn show_notification(&self, thread_id: &str, cx: &App) {
        let Some((project, meta)) = self.state.thread(thread_id) else { return };
        let Some(attention) = &meta.unseen else { return };
        let title = meta.title.as_deref().unwrap_or("New thread");
        cx.show_system_notification(attention::notification(
            thread_id,
            meta.agent.label(),
            &project.name,
            title,
            attention,
        ));
    }

    /// A click on a notification opens its thread; a button brings the notification back later.
    fn notification_response(
        &mut self,
        response: SystemNotificationResponse,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = response.tag.to_string();
        if self.state.thread(&thread_id).is_none() {
            return;
        }
        match response.action_id {
            None => {
                if let Some(thread) = self.threads.get(&thread_id) {
                    thread.update(cx, |t, cx| {
                        t.council = None;
                        cx.notify();
                    });
                }
                self.open_thread(&thread_id, window, cx);
                window.activate_window();
                attention::focus_on_hyprland();
            }
            Some(action) => {
                let Some(due) = attention::remind_at(&action, store::now()) else { return };
                self.state.reminders.retain(|r| r.thread_id != thread_id);
                self.state.reminders.push(Reminder { thread_id, due });
                self.save();
            }
        }
    }

    /// Show the notifications whose reminders are due, for threads still not looked at.
    /// Reminders due while TJ was closed show once it's open again.
    fn show_due_reminders(&mut self, cx: &mut Context<Self>) {
        let now = store::now();
        if !self.state.reminders.iter().any(|r| r.due <= now) {
            return;
        }
        let (due, later) = std::mem::take(&mut self.state.reminders).into_iter().partition(|r| r.due <= now);
        self.state.reminders = later;
        for reminder in due {
            self.show_notification(&reminder.thread_id, cx);
        }
        self.save();
    }

    /// The thread has been looked at: take its mark off, and drop its reminders.
    fn mark_seen(&mut self, thread_id: &str) {
        let reminders = self.state.reminders.len();
        self.state.reminders.retain(|r| r.thread_id != thread_id);
        let marked = self.state.thread_mut(thread_id).and_then(|meta| meta.unseen.take()).is_some();
        if marked || reminders != self.state.reminders.len() {
            self.save();
        }
    }

    /// Mark the thread on screen seen, if the user is looking at it.
    fn mark_shown_seen(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.active.clone().filter(|id| self.on_screen(id, cx)) {
            self.mark_seen(&id);
            cx.notify();
        }
    }

    // ---------- renaming, archiving, deleting ----------

    /// Edit a thread's title in place in the sidebar.
    fn start_rename(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, meta)) = self.state.thread(thread_id) else { return };
        let title = meta.title.clone().unwrap_or_default();
        self.begin_rename(RenameTarget::Thread(thread_id.to_string()), title, "Thread name", window, cx);
    }

    /// Edit a project's name in place in the sidebar.
    fn start_rename_project(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.project(project_id) else { return };
        let name = project.name.clone();
        self.begin_rename(RenameTarget::Project(project_id.to_string()), name, "Project name", window, cx);
    }

    fn begin_rename(
        &mut self,
        target: RenameTarget,
        value: String,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder));
        input.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all(window, cx);
        });
        let expected = target.clone();
        self._subscriptions.push(cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur)
                && this.renaming.as_ref().is_some_and(|(r, _)| *r == expected)
            {
                this.finish_rename(true, cx);
            }
        }));
        self.renaming = Some((target, input));
        cx.notify();
    }

    /// Keep (or drop) the name being typed. An empty title lets TJ name a thread again, or resets
    /// a project back to its folder's name.
    fn finish_rename(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some((target, input)) = self.renaming.take() else { return };
        if keep {
            let value = input.read(cx).value().trim().to_string();
            match target {
                RenameTarget::Thread(id) => self.rename_thread(&id, &value, cx),
                RenameTarget::Project(id) => self.rename_project(&id, &value, cx),
            }
        }
        if self.hover_overlay == Some(HoverOverlay::Sidebar)
            && self.hovered_panel != Some(HoverOverlay::Sidebar)
            && self.hovered_trigger != Some(HoverOverlay::Sidebar)
            && !self.overlay_pinned(HoverOverlay::Sidebar)
        {
            self.close_hover_overlay(cx);
        }
        cx.notify();
    }

    fn rename_thread(&mut self, thread_id: &str, title: &str, cx: &mut Context<Self>) {
        if let Some(thread) = self.threads.get(thread_id).cloned() {
            // The thread works out a fallback title for an empty one; sync_thread saves it.
            thread.update(cx, |t, cx| t.rename(title, cx));
        } else if let Some(meta) = self.state.thread_mut(thread_id) {
            meta.named = !title.is_empty();
            meta.title = meta.named.then(|| title.to_string()).or(meta.title.take());
            self.save();
        }
        cx.notify();
    }

    /// Rename a project in TJ. An empty name resets it to the folder's name.
    fn rename_project(&mut self, project_id: &str, name: &str, cx: &mut Context<Self>) {
        let name = name.trim();
        let Some(project) = self.state.project_mut(project_id) else { return };
        let new_name = if name.is_empty() { store::default_project_name(&project.path) } else { name.to_string() };
        if project.name == new_name {
            return;
        }
        project.name = new_name.clone();
        let path = project.path.clone();
        self.save();
        self.refresh_menus(cx);
        if let Some(view) = self.notes_views.get(project_id).cloned() {
            view.update(cx, |v, cx| v.set_project_name(new_name.clone(), cx));
        }
        if let Some(view) = self.prs_views.get(project_id).cloned() {
            view.update(cx, |v, cx| v.set_project_name(new_name.clone(), cx));
        }
        if self.notes.read(cx).book(project_id).is_some() {
            self.notes.update(cx, |n, cx| n.edit(project_id, &new_name, &path, |_| {}, cx));
        }
        cx.notify();
    }

    fn set_archived(&mut self, thread_id: &str, archived: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(meta) = self.state.thread_mut(thread_id) else { return };
        meta.archived = archived;
        if archived {
            self.state.watches.remove(thread_id);
            self.close_thread_tab(thread_id, cx);
            if self.active.as_deref() == Some(thread_id) {
                self.active = None;
                self.pick_active(thread_id, window, cx);
            }
        }
        self.save();
        cx.notify();
    }

    fn confirm_delete_thread(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let Some((_, meta)) = self.state.thread(thread_id) else { return };
        let title = meta.title.clone().unwrap_or_else(|| "New thread".into());
        let (workspace, id) = (cx.entity().downgrade(), thread_id.to_string());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (workspace, id) = (workspace.clone(), id.clone());
            alert
                .confirm()
                .title(format!("Delete “{title}”?"))
                .description("Its conversation, attached images and overview are deleted from TJ. Files the agent changed in the project are not touched.")
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = workspace.update(cx, |w, cx| w.delete_thread(&id, window, cx));
                    true
                })
        });
    }

    fn delete_thread(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_thread_tab(thread_id, cx);
        let was_active = self.active.as_deref() == Some(thread_id);
        if was_active {
            self.active = None;
            // Picked while the thread is still known, so its project's threads come first.
            self.pick_active(thread_id, window, cx);
        }
        self.renaming.take_if(|(target, _)| matches!(target, RenameTarget::Thread(id) if id == thread_id));
        // Dropping the view ends its Claude process.
        self.forget_councils(thread_id, cx);
        self.threads.remove(thread_id);
        if let Some(dir) = self.state.thread(thread_id).map(|(p, _)| p.path.clone()) {
            self.forget_snapshots(dir, vec![thread_id.to_owned()], cx);
        }
        self.state.remove_thread(thread_id);
        self.paths.delete_thread_files(thread_id);
        self.save();
        cx.notify();
    }

    fn confirm_remove_project(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let Some(project) = self.state.project(project_id) else { return };
        let (name, count) = (project.name.clone(), project.threads.len());
        let threads = match count {
            0 => "It has no threads.".to_string(),
            1 => "Its thread is deleted from TJ.".to_string(),
            n => format!("Its {n} threads are deleted from TJ."),
        };
        let (workspace, id) = (cx.entity().downgrade(), project_id.to_string());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (workspace, id) = (workspace.clone(), id.clone());
            alert
                .confirm()
                .title(format!("Remove {name} from TJ?"))
                .description(format!(
                    "{threads} The project's folder and files are not touched; add it again any time."
                ))
                .ok_text("Remove")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let _ = workspace.update(cx, |w, cx| w.remove_project(&id, window, cx));
                    true
                })
        });
    }

    fn remove_project(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.remove_project(project_id) else { return };
        self.delete_image_copy(project.image.clone());
        for meta in &project.threads {
            self.paths.delete_thread_files(&meta.id);
        }
        let threads = project.threads.iter().map(|t| t.id.clone()).collect();
        self.forget_snapshots(project.path.clone(), threads, cx);
        self.ecosystems.update(cx, |s, cx| s.drop_project(&project.id, cx));
        self.close_project(&project, window, cx);
        self.save();
        cx.notify();
    }

    /// Close what's open of a project that is gone from the state: its threads' views, panes
    /// and the rest. Its files are left as they are.
    fn close_project(&mut self, project: &store::Project, window: &mut Window, cx: &mut Context<Self>) {
        let project_id = project.id.as_str();
        self.found_icons.remove(project_id);
        for meta in &project.threads {
            self.forget_councils(&meta.id, cx);
            self.threads.remove(&meta.id);
        }
        // Its panes go too: their terminals' shells end with them.
        self.panes.remove(project_id);
        self.agents.remove(project_id);
        self.reviews.remove(project_id);
        self.githubs.remove(project_id);
        // Its notes stay on disk, for the notes tab's cleanup page or adding the folder again.
        self.notes_views.remove(project_id);
        self.prs_views.remove(project_id);
        self.pr_changes.retain(|key, _| !key.starts_with(&format!("{project_id}#")));
        self.changes.remove(project_id);
        self.checkouts.remove(&project.path);
        self.dirty_checked.remove(project_id);
        self.dirty_nudged.remove(project_id);
        self.sync_git_watches();
        self.show_archived.remove(project_id);
        self.renaming.take_if(|(target, _)| match target {
            RenameTarget::Project(id) => id == project_id,
            RenameTarget::Thread(id) => project.threads.iter().any(|t| &t.id == id),
        });
        if let Some(gone) = self.active.take_if(|id| project.threads.iter().any(|t| &t.id == id)) {
            self.pick_active(&gone, window, cx);
        }
    }

    // ---------- other machines ----------

    /// Watch the project files, so what another machine changes (through a synced data folder)
    /// shows here. Without a watcher, focusing the window still picks changes up.
    fn watch_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // OS watcher threads wake tasks from outside GPUI's test scheduler, so skip them in tests.
        if cfg!(test) {
            return;
        }
        let dir = self.paths.projects_dir();
        let _ = std::fs::create_dir_all(&dir);
        match crate::notes::watch_dir(&dir) {
            Ok((watcher, rx)) => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    while rx.recv().await.is_ok() {
                        // A sync writes several files at once: take them in together.
                        cx.background_executor().timer(Duration::from_millis(300)).await;
                        while rx.try_recv().is_ok() {}
                        if this
                            .update_in(cx, |w: &mut Workspace, window, cx| w.pick_up_project_files(window, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                self._projects_watch = Some((watcher, task));
            }
            Err(err) => eprintln!("tj: could not watch {}: {err}", dir.display()),
        }
    }

    /// Take in the project files as they are now: hidden projects whose folder turned up come
    /// back, other machines' changes are merged in, and projects removed elsewhere close here.
    fn pick_up_project_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.state.show_found();
        let rescan = self.state.rescan(&self.paths);
        if let Some(problem) = self.state.take_problems().pop() {
            self.problem = Some(problem.into());
        }
        for project in &rescan.removed {
            self.close_project(project, window, cx);
        }
        // Threads deleted on another machine.
        let gone: Vec<String> = self.threads.keys().filter(|id| self.state.thread(id).is_none()).cloned().collect();
        for id in gone {
            self.forget_councils(&id, cx);
            self.threads.remove(&id);
            if self.active.as_deref() == Some(id.as_str()) {
                self.active = None;
                self.pick_active(&id, window, cx);
            }
        }
        if found || rescan.changed {
            self.sync_git_watches();
            if found {
                self.save();
            }
            self.find_icons(cx);
            cx.notify();
        }
    }

    fn close_thread_tab(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        let Some(project_id) = self.state.thread(thread_id).map(|(p, _)| p.id.clone()) else { return };
        if let Some(panes) = self.panes.get(&project_id).cloned() {
            panes.update(cx, |p, cx| p.close_thread(thread_id, cx));
        }
    }

    /// After the active thread (`gone`) went away: the next thread in its project, else the
    /// first in any other project (archived ones aside), else nothing.
    fn pick_active(&mut self, gone: &str, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.state.thread(gone).map(|(p, _)| p.id.clone());
        let candidates = |same: bool| {
            self.state
                .projects
                .iter()
                .filter(|p| (Some(&p.id) == project.as_ref()) == same)
                .flat_map(|p| p.threads.iter())
                .find(|t| !t.archived && t.id != gone)
                .map(|t| t.id.clone())
        };
        let next = candidates(true).or_else(|| candidates(false));
        match next {
            Some(id) => self.open_thread(&id, window, cx),
            None => {
                self.state.selected_thread = None;
                self.sync_github_polling(cx);
            }
        }
    }

    // ---------- idle processes ----------

    /// Stop the Claude processes [`processes_to_stop`] picks, to free their memory.
    fn stop_idle_processes(&mut self, cx: &mut Context<Self>) {
        let idle: Vec<(String, Duration, bool)> = self
            .threads
            .iter()
            .filter_map(|(id, t)| t.read(cx).idle_for().map(|d| (id.clone(), d, self.active.as_ref() == Some(id))))
            .collect();
        for id in processes_to_stop(idle) {
            if let Some(thread) = self.threads.get(&id) {
                thread.update(cx, |t, _| t.stop_idle_process());
                cx.notify();
            }
        }
    }

    // ---------- history ----------

    /// The project's threads beyond the five recent sessions, last touched first. Only their saved
    /// details: a thread's conversation is read when it's opened.
    /// The project's sessions past the start screen's recent ones, last touched first; with
    /// `all`, the recent ones too. The session on show and archived ones are left out.
    pub(crate) fn history(&self, project_id: &str, all: bool) -> Vec<store::ThreadMeta> {
        let Some(project) = self.state.project(project_id) else { return Vec::new() };
        let (recent, older) = store::recent_threads(&project.threads, self.active.as_deref());
        let shown = if all { [recent, older].concat() } else { older };
        shown.into_iter().cloned().collect()
    }

    fn open_history(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_history_dialog(project_id, false, window, cx);
    }

    /// `/resume`: every other session in the thread's project, to switch to without going
    /// through a new thread's start screen.
    fn open_resume(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project_id) = self.state.thread(thread_id).map(|(p, _)| p.id.clone()) {
            self.open_history_dialog(&project_id, true, window, cx);
        }
    }

    fn open_history_dialog(&mut self, project_id: &str, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let Some(name) = self.state.project(project_id).map(|p| p.name.clone()) else { return };
        let workspace = cx.entity().downgrade();
        let id = project_id.to_string();
        let view = cx.new(|cx| crate::history::HistoryView::new(workspace, id, all, window, cx));
        let title =
            SharedString::from(if all { format!("Resume a session in {name}") } else { format!("{name} history") });
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            // Enter is the view's: letting the dialog confirm too schedules a deferred focus
            // restore to the thread we just left.
            dialog.w(px(560.)).title(title.clone()).on_ok(|_, _, _| false).child(shown.clone())
        });
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    pub(crate) fn new_thread(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.state.new_thread(project_id) {
            self.open_thread(&id, window, cx);
        }
    }

    /// The Add project dialog, starting in the folder the current project is in (home without
    /// one), so its neighbours are listed.
    fn add_project_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let base = self
            .active_project_id()
            .and_then(|id| self.project_by_id(&id))
            .or_else(|| self.state.projects.last())
            .and_then(|p| p.path.parent())
            .filter(|dir| dir.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(store::home_dir);
        let known = self.state.projects.iter().map(|p| p.path.clone()).collect();
        let workspace = cx.entity().downgrade();
        let view = cx.new(|cx| crate::add_project::AddProjectView::new(workspace, base, known, window, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            // Enter is the view's: it takes a pick before it adds, and stays open on an error.
            dialog.w(px(620.)).margin_top(px(90.)).title("Add project").on_ok(|_, _, _| false).child(shown.clone())
        });
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    /// Add a folder as a project, stamping the configured fresh-project default if it's new.
    fn add_project_with_defaults(&mut self, path: &Path, cx: &App) -> String {
        let default = self.effective_new_project_default(cx);
        let account = (default.agent == AgentKind::Claude)
            .then(|| self.accounts.resolve(default.account.as_deref(), None).id.clone());
        let known = self.state.projects.len();
        let id = self.state.add_project_with_default(path, Some(default.agent), account).id.clone();
        if self.state.projects.len() > known {
            self.inherit_checkout_settings(&id);
        }
        id
    }

    /// Add a folder as a project and start a thread in it.
    pub(crate) fn add_project(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.add_project_with_defaults(path, cx);
        self.bring_back_notes(&project, cx);
        self.find_icons(cx);
        self.sync_git_watches();
        self.check_dirty(cx);
        self.new_thread(&project, window, cx);
    }

    /// Pick the project's folder in the system file picker.
    pub(crate) fn browse_for_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update_in(cx, |this: &mut Workspace, window, cx| this.add_project(&path, window, cx));
        })
        .detach();
    }

    // ---------- uncommitted changes ----------

    /// The projects whose uncommitted files change soonest: those an agent works in, and the
    /// one on screen while the window is focused.
    fn lively_projects(&self, cx: &App) -> HashSet<String> {
        let mut lively: HashSet<String> = self
            .threads
            .iter()
            .filter(|(_, thread)| thread.read(cx).status == Status::Running)
            .filter_map(|(id, _)| self.state.thread(id).map(|(p, _)| p.id.clone()))
            .collect();
        if self.window_active {
            lively.extend(self.active_project_id());
        }
        lively
    }

    /// Watch `.git/` metadata directories (non-recursively) across open projects so commits,
    /// branch switches, staging, and worktree changes refresh the sidebar immediately without
    /// fast polling.
    fn watch_git_repos(&mut self, cx: &mut Context<Self>) {
        if cfg!(test) {
            return;
        }
        match GitWatch::new() {
            Ok((watch, rx)) => {
                let task = cx.spawn(async move |this, cx| {
                    while let Ok(first) = rx.recv().await {
                        cx.background_executor().timer(GIT_WATCH_COALESCE).await;
                        let mut projects = HashSet::new();
                        projects.insert(first);
                        while let Ok(id) = rx.try_recv() {
                            projects.insert(id);
                        }
                        let alive = this
                            .update(cx, |w: &mut Workspace, cx| {
                                w.dirty_nudged.extend(projects);
                                w.check_dirty(cx);
                            })
                            .is_ok();
                        if !alive {
                            break;
                        }
                    }
                });
                let mut watch = watch;
                watch._task = Some(task);
                self.git_watch = Some(watch);
                self.sync_git_watches();
            }
            Err(err) => eprintln!("tj: could not watch git metadata: {err}"),
        }
    }

    fn sync_git_watches(&mut self) {
        let Some(watch) = &mut self.git_watch else { return };
        let mut desired: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        for project in &self.state.projects {
            for dir in git_watch_dirs(&project.path) {
                desired.entry(dir).or_default().insert(project.id.clone());
            }
            if let Some(trees) = self.checkouts.get(&project.path) {
                for tree in trees {
                    if tree.path != project.path {
                        for dir in git_watch_dirs(&tree.path) {
                            desired.entry(dir).or_default().insert(project.id.clone());
                        }
                    }
                }
            }
        }
        watch.sync(desired);
    }

    /// Refresh checkout labels and Git status in the background for each project that is
    /// due a check: immediately (with a short cooldown) when nudged by the `.git/` watcher or a
    /// thread event, on a slow fallback interval for lively projects, every ten minutes for quiet
    /// ones, and less often for a folder `git status` is slow in (see [`dirty_wait`]).
    fn check_dirty(&mut self, cx: &mut Context<Self>) {
        if self.dirty_checking {
            return;
        }
        let lively = self.lively_projects(cx);
        let power_saver = crate::power_profile::power_saver(cx);
        let now = Instant::now();
        let mut next_nudge_delay: Option<Duration> = None;
        let folders: Vec<(String, PathBuf)> = self
            .state
            .projects
            .iter()
            .filter(|p| {
                let nudged = self.dirty_nudged.contains(&p.id);
                self.dirty_checked.get(&p.id).is_none_or(|last| {
                    let elapsed = now.saturating_duration_since(last.at);
                    let wait = if nudged {
                        dirty_nudge_wait(last.took)
                    } else {
                        dirty_wait(lively.contains(&p.id), power_saver, last.took)
                    };
                    if elapsed >= wait {
                        true
                    } else {
                        if nudged {
                            let rem = wait - elapsed;
                            next_nudge_delay = Some(next_nudge_delay.map_or(rem, |d| d.min(rem)));
                        }
                        false
                    }
                })
            })
            .map(|p| (p.id.clone(), p.path.clone()))
            .collect();
        if let Some(delay) = next_nudge_delay {
            self._dirty_nudge_retry = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |w: &mut Workspace, cx| {
                    w._dirty_nudge_retry = None;
                    w.check_dirty(cx);
                });
            }));
        }
        if folders.is_empty() {
            return;
        }
        for (id, _) in &folders {
            self.dirty_nudged.remove(id);
        }
        self.dirty_checking = true;
        cx.spawn(async move |this, cx| {
            let results: Vec<_> = cx
                .background_executor()
                .spawn(async move {
                    // Several open projects can share the same worktree list.
                    let mut scanned = HashMap::<PathBuf, Vec<Checkout>>::new();
                    folders
                        .into_iter()
                        .map(|(id, path)| {
                            let start = Instant::now();
                            let trees = scanned.remove(&path).unwrap_or_else(|| {
                                let trees = git_checkouts(&path);
                                for tree in &trees {
                                    if tree.path != path {
                                        scanned.insert(tree.path.clone(), trees.clone());
                                    }
                                }
                                trees
                            });
                            (id, trees, DirtyChecked { at: Instant::now(), took: start.elapsed() })
                        })
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                this.dirty_checking = false;
                let mut changed = false;
                for (id, trees, checked) in results {
                    // Removed while the check ran.
                    let Some(project) = this.state.project(&id) else { continue };
                    let path = &project.path;
                    if this.checkouts.get(path) != Some(&trees) {
                        // Refresh the whole group even when only one member was due
                        // for a check. Otherwise an idle main checkout can mask a
                        // branch change in the active worktree.
                        for tree in &trees {
                            if tree.path != *path && this.checkouts.contains_key(&tree.path) {
                                this.checkouts.insert(tree.path.clone(), trees.clone());
                            }
                        }
                        this.checkouts.insert(path.clone(), trees);
                        changed = true;
                    }
                    this.dirty_checked.insert(id, checked);
                }
                if changed {
                    this.sync_git_watches();
                    cx.notify();
                }
                if !this.dirty_nudged.is_empty() {
                    this.check_dirty(cx);
                }
            });
        })
        .detach();
    }

    // ---------- project pictures ----------

    /// Look, in the background, for an icon in each project not searched yet.
    fn find_icons(&mut self, cx: &mut Context<Self>) {
        for project in &self.state.projects {
            if self.found_icons.contains_key(&project.id) {
                continue;
            }
            // Mark it searched now, so it's searched once.
            self.found_icons.insert(project.id.clone(), None);
            let (id, path, name) = (project.id.clone(), project.path.clone(), project.name.clone());
            cx.spawn(async move |this, cx| {
                let icon =
                    cx.background_executor().spawn(async move { crate::project_image::find_icon(&path, &name) }).await;
                let _ = this.update(cx, |this: &mut Workspace, cx| {
                    if icon.is_some() && this.found_icons.contains_key(&id) {
                        this.found_icons.insert(id, icon);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// The picture to show for a project: the chosen one, else the icon found in it; `None` for
    /// its initials.
    fn project_picture(&self, project: &store::Project) -> Option<PathBuf> {
        match &project.image {
            Some(store::ProjectImage::Initials) => None,
            Some(store::ProjectImage::File { path }) if path.is_file() => Some(path.clone()),
            // A chosen picture that has gone missing falls back to the project's own icon.
            _ => self.found_icons.get(&project.id).cloned().flatten(),
        }
    }

    fn choose_project_image(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use as project image".into()),
        });
        let project_id = project_id.to_string();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this: &mut Workspace, cx| {
                if let Err(err) = this.use_image_file(&project_id, &path) {
                    this.problem =
                        Some(format!("Could not use {} as the project image: {err:#}", path.display()).into());
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Copy `source` into TJ's data folder (so the picture stays if the original moves) and use it.
    fn use_image_file(&mut self, project_id: &str, source: &std::path::Path) -> anyhow::Result<()> {
        anyhow::ensure!(crate::project_image::is_image(source), "it isn't an image TJ can show");
        let dir = self.paths.project_images_dir();
        std::fs::create_dir_all(&dir)?;
        let ext = source.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_else(|| "png".into());
        // A fresh name each time, so the image cache never shows the previous picture.
        let copy = dir.join(format!("{project_id}-{}.{ext}", &store::new_id()[..8]));
        std::fs::copy(source, &copy)?;
        self.set_project_image(project_id, Some(store::ProjectImage::File { path: copy }));
        Ok(())
    }

    /// Set (or, with `None`, reset to the found icon) a project's picture, deleting the copy of
    /// the one it replaces.
    fn set_project_image(&mut self, project_id: &str, image: Option<store::ProjectImage>) {
        let Some(project) = self.state.project_mut(project_id) else { return };
        let old = std::mem::replace(&mut project.image, image);
        self.delete_image_copy(old);
        self.problem = None;
        self.save();
    }

    fn delete_image_copy(&self, image: Option<store::ProjectImage>) {
        if let Some(store::ProjectImage::File { path }) = image
            && path.starts_with(self.paths.project_images_dir())
        {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The project's picture, or its initials on the accent colour, `size` pixels square.
    pub(crate) fn project_avatar(&self, project: &store::Project, size: f32, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (accent, accent_fg) = (theme.primary, theme.primary_foreground);
        let name = project.name.clone();
        let badge = move || {
            div()
                .flex_none()
                .size(px(size))
                .rounded_sm()
                .bg(accent)
                .text_color(accent_fg)
                .text_size(px((size * 0.5).round()))
                .font_weight(FontWeight::BOLD)
                .flex()
                .items_center()
                .justify_center()
                .child(initials(&name))
                .into_any_element()
        };
        match self.project_picture(project) {
            Some(path) => img(path)
                .flex_none()
                .size(px(size))
                .rounded_sm()
                .object_fit(ObjectFit::Contain)
                .with_fallback(badge)
                .into_any_element(),
            None => badge(),
        }
    }

    /// What a project's right-click menu can offer about its picture.
    fn image_choices(&self, project_id: &str, cx: &Context<Self>) -> ImageChoices {
        let project = self.state.project(project_id);
        ImageChoices {
            workspace: cx.entity(),
            project_id: project_id.to_string(),
            showing: project.is_some_and(|p| self.project_picture(p).is_some()),
            chosen: project.is_some_and(|p| p.image.is_some()),
            found: self.found_icons.get(project_id).is_some_and(Option::is_some),
        }
    }

    // ---------- accounts and modes ----------

    fn switch_account(&mut self, account_id: &str, cx: &mut Context<Self>) {
        let (Some(thread), Some(account)) = (self.active_thread(), self.accounts.get(account_id).cloned()) else {
            return;
        };
        let config_dir = account.config_path(&self.home);
        thread.update(cx, |t, cx| t.set_account(&account.id, &account.name, config_dir, cx));
        self.load_models(&account.id, cx);
        if let Some(path) = self.active_project().map(|p| p.path.clone()) {
            self.load_commands(&account.id, &path, cx);
        }
        self.refresh_menus(cx);
        self.maybe_refresh_active_usage(cx);
    }

    /// Refresh the active thread's account usage in the background if the saved reading is older
    /// than the configured staleness threshold.
    fn maybe_refresh_active_usage(&mut self, cx: &mut Context<Self>) {
        self.refresh_active_usage(false, cx);
    }

    /// Refresh the active thread's account usage. When `force` is false, skips if automatic
    /// refresh is off, the saved reading is still fresh, or a recent probe failed.
    fn refresh_active_usage(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(thread) = self.active_thread() else { return };
        let (agent, account_id, usage_key) = {
            let t = thread.read(cx);
            (t.agent_kind, t.account_id.clone(), t.usage_key())
        };
        if !agent.supports_usage_refresh() {
            return;
        }
        if crate::accounts::blocked_reason(cx, agent).is_some() {
            return;
        }
        if !force {
            let max_age_secs = cx
                .try_global::<Settings>()
                .map_or(i64::from(Settings::DEFAULT_USAGE_REFRESH_MINUTES) * 60, Settings::usage_refresh_secs);
            if max_age_secs <= 0
                || !crate::usage::Usage::is_stale(cx, &usage_key, chrono::Utc::now().timestamp(), max_age_secs)
            {
                return;
            }
            if self.usage_failed.get(&usage_key).is_some_and(|at| at.elapsed() < USAGE_FAILURE_COOLDOWN) {
                return;
            }
        }
        #[cfg(test)]
        if let Some(fetcher) = self.usage_fetcher.clone() {
            if !crate::usage::Usage::start_refresh(cx, &usage_key) {
                return;
            }
            let key = usage_key.clone();
            cx.spawn(async move |this, cx| {
                let result = cx.background_executor().spawn(async move { fetcher(agent, &key) }).await;
                let _ = this.update(cx, |this: &mut Workspace, cx| {
                    this.apply_usage_probe(&usage_key, agent, result, cx);
                });
            })
            .detach();
            return;
        }
        if self.no_summaries {
            return;
        }
        if !crate::usage::Usage::start_refresh(cx, &usage_key) {
            return;
        }
        if matches!(agent, AgentKind::Claude | AgentKind::Codex) {
            // Reuse a live session on this account rather than spawning another process.
            let reused = self.threads.values().any(|t| {
                let t = t.read(cx);
                t.agent_kind == agent
                    && (agent == AgentKind::Codex || t.account_id == account_id)
                    && t.request_live_usage()
            });
            if reused {
                let key = usage_key;
                cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(LIVE_USAGE_TIMEOUT).await;
                    cx.update(|cx| crate::usage::Usage::finish_refresh(cx, &key));
                })
                .detach();
                return;
            }
        }
        match agent {
            AgentKind::Claude => {
                let config_dir = self.accounts.get(&account_id).and_then(|a| a.config_path(&self.home));
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { crate::agent::claude::fetch_usage(config_dir.as_deref()) })
                        .await;
                    let _ = this.update(cx, |this: &mut Workspace, cx| {
                        this.apply_usage_probe(&usage_key, agent, result, cx);
                    });
                })
                .detach();
            }
            AgentKind::Antigravity | AgentKind::Codex => {
                let cwd = self.active_project().map(|p| p.path.clone()).unwrap_or_else(std::env::temp_dir);
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let windows = if agent == AgentKind::Codex {
                                crate::agent::acp::codex_usage(&cwd)?
                            } else {
                                crate::agent::acp::antigravity_usage(Path::new("agy"), &cwd)?
                            };
                            Ok(crate::agent::claude::UsageSnapshot {
                                plan: None,
                                windows: (agent == AgentKind::Codex || !windows.is_empty()).then_some(windows),
                            })
                        })
                        .await;
                    let _ = this.update(cx, |this: &mut Workspace, cx| {
                        this.apply_usage_probe(&usage_key, agent, result, cx);
                    });
                })
                .detach();
            }
            _ => crate::usage::Usage::finish_refresh(cx, &usage_key),
        }
    }

    fn apply_usage_probe(
        &mut self,
        usage_key: &str,
        agent: AgentKind,
        result: anyhow::Result<crate::agent::claude::UsageSnapshot>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(snapshot) => {
                let now = chrono::Utc::now().timestamp();
                self.usage_failed.remove(usage_key);
                crate::usage::Usage::update(cx, usage_key, |u| {
                    if let Some(plan) = snapshot.plan {
                        u.plan = Some(plan);
                    }
                    if let Some(windows) = snapshot.windows {
                        u.replace(windows);
                    }
                    u.updated_at = Some(now);
                });
            }
            Err(err) => {
                self.usage_failed.insert(usage_key.to_string(), Instant::now());
                eprintln!("tj: could not read {}'s usage: {err:#}", agent.label());
            }
        }
        crate::usage::Usage::finish_refresh(cx, usage_key);
    }

    fn continue_with(&mut self, id: &str, agent: AgentKind, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get(id).cloned() else { return };
        if !thread.update(cx, |t, cx| t.check_transfer(agent, cx)) {
            return;
        }
        let Some(meta) = self.state.thread_mut(id) else { return };
        let previous = meta.clone();
        meta.handoff_from = Some(thread.read(cx).agent_kind);
        meta.agent = agent;
        meta.model = None;
        meta.effort = None;
        meta.session_id = None;
        meta.session_account = None;
        // Commit the destination and retry intent together before the transcript
        // marker or any provider call. A restart can reconstruct a missing marker.
        if let Err(err) = self.state.save(&self.paths) {
            if let Some(meta) = self.state.thread_mut(id) {
                *meta = previous;
            }
            self.save();
            self.problem = Some(format!("Could not save handoff: {err:#}").into());
            cx.notify();
            return;
        }
        let Some((mut setup, backend)) = self.thread_config(id, cx) else { return };
        setup.transcript = Some(self.paths.transcript(id));
        thread.update(cx, |t, cx| t.continue_with(agent, setup, backend, cx));
        self.sync_thread(id, cx);
        self.refresh_menus(cx);
        cx.notify();
    }

    /// Run a thread that hasn't started with another agent. Its view is made again for the
    /// new agent, keeping what was typed.
    fn switch_agent(&mut self, thread_id: &str, agent: AgentKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get(thread_id).cloned() else { return };
        let (fresh, current, draft) = {
            let t = thread.read(cx);
            (t.is_fresh(), t.agent_kind, t.prompt_text(cx))
        };
        if !fresh || current == agent {
            return;
        }
        let Some(meta) = self.state.thread_mut(thread_id) else { return };
        meta.agent = agent;
        // Model names belong to the agent that offered them.
        meta.model = None;
        meta.effort = None;
        meta.session_id = None;
        self.threads.remove(thread_id);
        self.open_thread(thread_id, window, cx);
        if let Some(thread) = self.threads.get(thread_id).cloned() {
            thread.update(cx, |t, cx| t.set_prompt(&draft, window, cx));
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
        }
    }

    fn make_project_default_agent(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.active_thread() else { return };
        let agent = thread.read(cx).agent_kind;
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        if let Some(project) = self.state.project_mut(&project_id) {
            project.agent = (agent != AgentKind::Claude).then_some(agent);
        }
        self.save();
        self.refresh_menus(cx);
        cx.notify();
    }

    /// Keep the models a thread's session listed, for its agent's new threads.
    fn keep_listed_models(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        let Some(thread) = self.threads.get(thread_id) else { return };
        let (agent, models) = {
            let t = thread.read(cx);
            (t.agent_kind, t.listed_models.clone())
        };
        let Some(models) = models else { return };
        if self.state.agent_models.get(&agent) != Some(&models) {
            self.state.agent_models.insert(agent, models);
            self.save();
            self.refresh_menus(cx);
        }
    }

    fn make_project_default_account(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.active_thread() else { return };
        let account = thread.read(cx).account_id.clone();
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        if let Some(project) = self.state.project_mut(&project_id) {
            project.account = Some(account);
        }
        if let Some(id) = self.active.clone() {
            self.sync_thread(&id, cx);
        }
        self.refresh_menus(cx);
        cx.notify();
    }

    fn make_project_default_mode(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.active_thread() else { return };
        let mode = thread.read(cx).mode;
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        if let Some(project) = self.state.project_mut(&project_id) {
            project.mode = Some(mode);
        }
        if let Some(id) = self.active.clone() {
            self.sync_thread(&id, cx);
        }
        self.refresh_menus(cx);
        cx.notify();
    }

    /// Open the project's terminal and start `claude auth login` for the thread's account.
    fn log_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.active_thread() else { return };
        let (account_id, agent) = {
            let t = thread.read(cx);
            (t.account_id.clone(), t.agent_kind)
        };
        if agent == AgentKind::Claude {
            let _ = self.log_in_claude_account(&account_id, false, window, cx);
        } else {
            let _ = self.sign_in_agent(agent, window, cx);
        }
    }

    /// Run `claude auth login` (optionally logging out first) for `account_id` in the active
    /// project's terminal. Returns `Err` with the command to run if no project is open.
    pub(crate) fn log_in_claude_account(
        &mut self,
        account_id: &str,
        logout_first: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(account) = self.accounts.get(account_id).cloned() else {
            return Err("Account not found.".into());
        };
        let prefix = match crate::accounts::claude_home(account.config_path(&self.home).as_deref(), &self.home) {
            Some(dir) => format!("CLAUDE_CONFIG_DIR={}", shell_quote(&dir.display().to_string())),
            None => "env -u CLAUDE_CONFIG_DIR OMARCHY_AGENT_CLAUDE_HOME=".to_string(),
        };
        let binary = crate::agent::claude::claude_binary().map_err(|err| err.to_string())?;
        let binary = shell_quote(&binary.to_string_lossy());
        let command = if logout_first {
            format!("{prefix} {binary} auth logout; {prefix} {binary} auth login")
        } else {
            format!("{prefix} {binary} auth login")
        };
        self.send_terminal_command(&command, window, cx)
    }

    /// Open the active project's terminal to sign in to a non-Claude agent (e.g. Antigravity).
    pub(crate) fn sign_in_agent(
        &mut self,
        agent: AgentKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let command = match agent {
            AgentKind::Antigravity => "agy",
            AgentKind::Codex => "codex login",
            _ => return Err(format!("Sign-in command is not configured for {}.", agent.label())),
        };
        self.send_terminal_command(command, window, cx)
    }

    fn send_terminal_command(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else {
            return Err(format!("Open a project first, or run in a terminal: {command}"));
        };
        let Some(panes) = self.project_panes(&project_id, None, window, cx) else {
            return Err(format!("Could not open a terminal. Run: {command}"));
        };
        if panes.read(cx).any_terminal().is_none() {
            panes.update(cx, |p, cx| p.new_terminal(window, cx));
        }
        if let Some(term) = panes.read(cx).any_terminal() {
            term.update(cx, |t, _| t.type_text(&format!("{command}\r")));
            let focus = term.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            cx.notify();
            Ok(())
        } else {
            Err(format!("Could not open a terminal. Run: {command}"))
        }
    }

    /// Open a terminal tab in the thread's project with `command` on its command line, not run:
    /// the user reads it, edits it if need be, and presses Enter.
    fn run_in_terminal(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.stage_terminal_command(command, window, cx);
    }

    /// Like [`run_in_terminal`], reporting a hint when no project or terminal is available.
    pub(crate) fn stage_terminal_command(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else {
            return Err(format!("Open a project first, or run in a terminal: {command}"));
        };
        let Some(panes) = self.project_panes(&project_id, None, window, cx) else {
            return Err(format!("Could not open a terminal. Run: {command}"));
        };
        let Some(term) = panes.update(cx, |p, cx| p.new_project_terminal(window, cx)) else {
            return Err(format!("Could not open a terminal. Run: {command}"));
        };
        crate::terminal::TerminalView::insert_command(&term, command.to_string(), cx);
        let focus = term.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
        Ok(())
    }

    /// Change a setting, save it, and re-apply the theme if following it was switched.
    pub(crate) fn update_settings(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Settings)) {
        if !cx.has_global::<Settings>() {
            cx.set_global(Settings::default());
        }
        let before = cx.global::<Settings>().clone();
        cx.update_global::<Settings, _>(|settings, _| change(settings));
        let after = cx.global::<Settings>().clone();
        if after == before {
            return;
        }
        if let Err(err) = after.save(&self.paths) {
            self.problem = Some(format!("Could not save settings: {err:#}").into());
        }
        let fonts_changed = (&after.ui_font, &after.mono_font) != (&before.ui_font, &before.mono_font);
        if after.follow_omarchy_theme != before.follow_omarchy_theme || fonts_changed {
            crate::omarchy::apply(cx, after.follow_omarchy_theme);
        }
        if after.keybindings != before.keybindings {
            crate::keybindings::apply(cx);
        }
        if after.usage_refresh_minutes != before.usage_refresh_minutes && after.usage_refresh_minutes > 0 {
            self.maybe_refresh_active_usage(cx);
        }
        cx.notify();
    }

    // ---------- settings and the switcher ----------

    pub(crate) fn paths(&self) -> &Paths {
        &self.paths
    }

    pub(crate) fn home(&self) -> &std::path::Path {
        &self.home
    }

    pub(crate) fn accounts(&self) -> &Accounts {
        &self.accounts
    }

    pub(crate) fn installed_tools(&self) -> InstalledTools {
        self.installed_tools
    }

    pub(crate) fn available_agents(&self) -> Vec<AgentKind> {
        self.installed_tools.thread_agents()
    }

    /// Re-check which external agent executables are installed on `PATH` without restarting TJ.
    pub(crate) fn refresh_tools(&mut self, cx: &mut Context<Self>) {
        let prev = self.installed_tools;
        let next = (self.detect_tools)();
        self.installed_tools = next;
        if !next.codex_cli {
            self.codex_cli_models = None;
        }
        if next != prev {
            if !prev.codex_acp && next.codex_acp {
                self.codex_models_requested = false;
            }
            if !prev.agy && next.agy && self.agy_models.as_ref().is_some_and(Vec::is_empty) {
                self.agy_models = None;
            }
            self.refresh_menus(cx);
            self.load_helper_models(cx);
            cx.notify();
        } else if next.codex_cli && !self.no_summaries {
            self.load_codex_cli_models(cx);
        }
    }

    /// Re-inspect all configured Claude accounts on disk and installed AI tools, updating the live guard.
    /// Stops any running Claude processes immediately if a conflict or drift is detected.
    pub(crate) fn recheck_accounts(&mut self, cx: &mut Context<Self>) {
        self.refresh_tools(cx);
        let was_blocked = cx.try_global::<crate::accounts::AccountGuard>().is_some_and(|g| g.claude.is_blocked());
        if crate::accounts::auto_pin_clean_identities(&mut self.accounts, &self.home) {
            let _ = self.accounts.save(&self.paths);
        }
        let audit = crate::accounts::audit_claude_accounts(&self.accounts, &self.home);
        let now_blocked = audit.is_blocked();
        cx.set_global(crate::accounts::AccountGuard {
            claude: audit,
            accounts: Some(self.accounts.clone()),
            home: Some(self.home.clone()),
        });
        cx.set_global(account_dirs(&self.accounts, &self.home, !self.no_summaries));
        if now_blocked {
            let threads: Vec<_> = self.threads.values().cloned().collect();
            for thread in threads {
                thread.update(cx, |t, cx| t.stop_claude_process(cx));
            }
        } else if was_blocked {
            if let Some(thread) = self.active_thread() {
                let account_id = thread.read(cx).account_id.clone();
                self.load_models(&account_id, cx);
                if let Some(path) = self.active_project().map(|p| p.path.clone()) {
                    self.load_commands(&account_id, &path, cx);
                }
            }
            self.maybe_refresh_active_usage(cx);
        }
        cx.notify();
    }

    /// The AI tool + account pairs offered for "Default for new projects".
    pub(crate) fn project_default_options(&self) -> Vec<ProjectDefaultOption> {
        let mut options: Vec<ProjectDefaultOption> = self
            .accounts
            .accounts
            .iter()
            .map(|a| ProjectDefaultOption {
                value: crate::settings::ProjectDefault { agent: AgentKind::Claude, account: Some(a.id.clone()) },
                label: format!("Claude · {}", a.name),
                section: "Claude".into(),
            })
            .collect();
        for agent in self.available_agents().into_iter().filter(|&a| a != AgentKind::Claude) {
            options.push(ProjectDefaultOption {
                value: crate::settings::ProjectDefault { agent, account: None },
                label: agent.label().to_string(),
                section: "Other tools".into(),
            });
        }
        options
    }

    /// The effective AI tool + account for newly added projects.
    pub(crate) fn effective_new_project_default(&self, cx: &App) -> crate::settings::ProjectDefault {
        let configured = cx.try_global::<Settings>().and_then(|s| s.new_project_default.clone());
        match configured {
            Some(crate::settings::ProjectDefault { agent: AgentKind::Claude, account }) => {
                let id = self.accounts.resolve(account.as_deref(), None).id.clone();
                crate::settings::ProjectDefault { agent: AgentKind::Claude, account: Some(id) }
            }
            Some(other) if self.available_agents().contains(&other.agent) => {
                crate::settings::ProjectDefault { agent: other.agent, account: None }
            }
            _ => crate::settings::ProjectDefault {
                agent: AgentKind::Claude,
                account: Some(self.accounts.resolve(None, None).id.clone()),
            },
        }
    }

    /// Set the AI tool + account for newly added projects (existing projects stay unchanged).
    pub(crate) fn set_new_project_default(&mut self, default: crate::settings::ProjectDefault, cx: &mut Context<Self>) {
        self.update_settings(cx, |s| s.new_project_default = Some(default));
    }

    /// Add a new Claude account to `accounts.toml`.
    pub(crate) fn add_account(
        &mut self,
        name: String,
        config_dir: Option<String>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<String> {
        let name = name.trim().to_string();
        anyhow::ensure!(!name.is_empty(), "Account name cannot be empty.");
        let config_dir = config_dir.map(|d| d.trim().to_string()).filter(|d| !d.is_empty());
        let id = self.accounts.unique_id(&name);
        self.accounts.accounts.push(store::Account { id: id.clone(), name, config_dir, expected: None });
        self.accounts.save(&self.paths)?;
        self.recheck_accounts(cx);
        self.refresh_menus(cx);
        cx.notify();
        Ok(id)
    }

    /// Rename a Claude account or change its config directory in `accounts.toml`.
    pub(crate) fn update_account(
        &mut self,
        id: &str,
        name: String,
        config_dir: Option<String>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let name = name.trim().to_string();
        anyhow::ensure!(!name.is_empty(), "Account name cannot be empty.");
        let config_dir = config_dir.map(|d| d.trim().to_string()).filter(|d| !d.is_empty());
        let account = self.accounts.get_mut(id).ok_or_else(|| anyhow::anyhow!("Account not found."))?;
        let dir_changed = account.config_dir != config_dir;
        account.name = name.clone();
        account.config_dir = config_dir;
        if dir_changed {
            // Re-evaluate identity for the new directory instead of holding the old dir's pin.
            account.expected = None;
        }
        let resolved_dir = self.accounts.get(id).and_then(|a| a.config_path(&self.home));
        self.accounts.save(&self.paths)?;
        if dir_changed {
            self.models.remove(id);
            self.commands.retain(|(acc, _), _| acc != id);
        }
        // Update open threads showing this account's name or config dir.
        for thread in self.threads.values() {
            thread.update(cx, |t, cx| {
                if t.account_id == id {
                    t.account_name = name.clone();
                    if dir_changed {
                        t.update_claude_config_dir(resolved_dir.clone(), cx);
                    }
                    cx.notify();
                }
            });
        }
        self.recheck_accounts(cx);
        self.refresh_menus(cx);
        cx.notify();
        Ok(())
    }

    /// Remove a Claude account from `accounts.toml` (files on disk are untouched).
    pub(crate) fn remove_account(&mut self, id: &str, cx: &mut Context<Self>) -> anyhow::Result<()> {
        anyhow::ensure!(self.accounts.accounts.len() > 1, "At least one Claude account must remain.");
        let ix = self
            .accounts
            .accounts
            .iter()
            .position(|a| a.id == id)
            .ok_or_else(|| anyhow::anyhow!("Account not found."))?;
        self.accounts.accounts.remove(ix);
        if self.accounts.default == id {
            self.accounts.default = self.accounts.accounts[0].id.clone();
        }
        self.accounts.save(&self.paths)?;
        self.models.remove(id);
        self.commands.retain(|(acc, _), _| acc != id);
        // Move any open threads that were on the removed account onto the fallback account so
        // they cannot keep spawning Claude with the deleted account's config directory.
        let fallback = self.accounts.resolve(None, None).clone();
        let fallback_dir = fallback.config_path(&self.home);
        for thread in self.threads.values() {
            thread.update(cx, |t, cx| {
                if t.account_id == id {
                    t.set_account(&fallback.id, &fallback.name, fallback_dir.clone(), cx);
                }
            });
        }
        // Keep `new_project_default` valid if it named the removed account.
        let reset_default = cx.try_global::<Settings>().is_some_and(|s| {
            matches!(
                &s.new_project_default,
                Some(crate::settings::ProjectDefault { agent: AgentKind::Claude, account: Some(acc) }) if acc == id
            )
        });
        if reset_default {
            let fallback_id = fallback.id.clone();
            self.update_settings(cx, |s| {
                s.new_project_default =
                    Some(crate::settings::ProjectDefault { agent: AgentKind::Claude, account: Some(fallback_id) });
            });
        }
        self.recheck_accounts(cx);
        self.refresh_menus(cx);
        cx.notify();
        Ok(())
    }

    /// Pin the currently detected login in `id`'s config directory as its expected identity
    /// (allowed only when it doesn't collide with another configured account).
    pub(crate) fn confirm_account_identity(&mut self, id: &str, cx: &mut Context<Self>) -> anyhow::Result<()> {
        let audit = crate::accounts::audit_claude_accounts(&self.accounts, &self.home);
        let status = audit.status(id).ok_or_else(|| anyhow::anyhow!("Account not found."))?;
        anyhow::ensure!(
            !status.has_duplicate(),
            "Cannot confirm while another account is using the same login or config directory."
        );
        let detected = status
            .detected
            .clone()
            .ok_or_else(|| anyhow::anyhow!("No Claude login detected in this directory yet."))?;
        let account = self.accounts.get_mut(id).ok_or_else(|| anyhow::anyhow!("Account not found."))?;
        account.expected = Some(detected);
        self.accounts.save(&self.paths)?;
        self.recheck_accounts(cx);
        cx.notify();
        Ok(())
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_tab(crate::settings_view::SettingsTab::General, window, cx);
    }

    pub(crate) fn open_settings_tab(
        &mut self,
        tab: crate::settings_view::SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_hover_overlay(cx);
        self.recheck_accounts(cx);
        self.load_helper_models(cx);
        let workspace = cx.entity().downgrade();
        let view = cx.new(|cx| {
            let mut v = crate::settings_view::SettingsView::new(workspace, window, cx);
            v.select_tab(tab, cx);
            v
        });
        self.settings_view = Some(view.downgrade());
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, _, _| dialog.w(px(740.)).title("Settings").child(shown.clone()));
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    fn start_update_check(&mut self, cx: &mut Context<Self>) {
        let Some(target) = crate::update::Target::detect() else { return };
        self._update_check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(crate::update::FIRST_CHECK).await;
            loop {
                let (should_run, next_wait) = this
                    .read_with(cx, |w: &Workspace, cx| {
                        let power_saver = crate::power_profile::power_saver(cx);
                        let run = !power_saver || w.window_active;
                        (run, crate::update::check_interval(power_saver))
                    })
                    .unwrap_or((false, crate::update::CHECK_EVERY));
                if should_run {
                    let check_target = target.clone();
                    let result =
                        cx.background_executor().spawn(async move { crate::update::check(&check_target) }).await;
                    let alive = this
                        .update(cx, |w: &mut Workspace, cx| {
                            // Only update state on a clean answer; a transient network failure keeps
                            // whatever we last knew.
                            if let Ok(found) = result {
                                let next =
                                    found.filter(|u| w.installed_update_sha.as_deref() != Some(u.remote_sha.as_str()));
                                if w.available_update != next {
                                    w.available_update = next;
                                    cx.notify();
                                }
                            }
                        })
                        .is_ok();
                    if !alive {
                        break;
                    }
                } else if this.upgrade().is_none() {
                    break;
                }
                cx.background_executor().timer(next_wait).await;
            }
        }));
    }

    fn open_update_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let Some(update) = self.available_update.clone() else { return };
        let repo = crate::update::Target::detect()
            .map(|t| t.repo)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
        #[cfg(test)]
        let shell_override = self.update_shell_override.clone();
        #[cfg(not(test))]
        let shell_override = None;
        let workspace = cx.entity().downgrade();
        let view = cx.new(|cx| crate::update::UpdateView::new(workspace, repo, update, shell_override, window, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, window, cx| crate::update::dialog(dialog, &shown, window, cx));
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    pub(crate) fn mark_update_installed(&mut self, sha: String, cx: &mut Context<Self>) {
        self.installed_update_sha = Some(sha.clone());
        if self.available_update.as_ref().is_some_and(|u| u.remote_sha == sha) {
            self.available_update = None;
        }
        cx.notify();
    }

    pub(crate) fn restart_after_update(&mut self, cx: &mut Context<Self>) {
        self.save_layouts(cx);
        if let Some(binary) = crate::update::restart_binary(&self.home) {
            // The host is stopped by systemd, which then starts the new one.
            let started = if crate::remote::is_host() {
                crate::remote::restart_host(&binary)
            } else {
                std::process::Command::new(&binary).spawn().map(|_| cx.quit()).map_err(Into::into)
            };
            match started {
                Ok(()) => {}
                Err(err) => {
                    self.problem = Some(format!("Could not restart TJ ({}): {err}", binary.display()).into());
                    cx.notify();
                }
            }
        }
    }

    fn open_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_overlay(cx);
        let workspace = cx.entity().downgrade();
        // Start on the session to switch to, if there is one.
        let session = self.active_sessions(cx).iter().position(|s| !s.current);
        let view = cx.new(|cx| crate::switcher::SwitcherView::new(workspace, session, window, cx));
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            // Enter is the view's: letting the dialog confirm too schedules a deferred focus
            // restore to whatever was focused before, stealing focus back to an unmounted thread.
            dialog.w(px(620.)).margin_top(px(90.)).close_button(false).on_ok(|_, _, _| false).child(shown.clone())
        });
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    /// The sessions in use, in the sidebar's order, for the switcher: working, waiting for you, not
    /// looked at since they finished, or idle with their agent still running.
    pub(crate) fn active_sessions(&self, cx: &App) -> Vec<crate::switcher::Session> {
        let mut sessions = Vec::new();
        for (header, trees) in self.sidebar_groups() {
            for tree in &trees {
                let Some(project) = self.state.projects.iter().find(|p| p.path == tree.path) else { continue };
                let (_, label) = tree.sidebar_entry(&header.path);
                sessions.extend(project.threads.iter().filter(|t| !t.archived).filter_map(|t| {
                    let thread = self.threads.get(&t.id).map(|v| v.read(cx));
                    let status = thread.map_or(Status::Idle, |v| v.status);
                    let unseen = t.unseen.as_ref().map(|a| a.kind);
                    let in_use = status != Status::Idle || unseen.is_some() || thread.is_some_and(|v| v.has_agent());
                    in_use.then(|| crate::switcher::Session {
                        thread_id: t.id.clone(),
                        project_id: header.id.clone(),
                        project_name: header.name.clone(),
                        label: label.clone(),
                        title: t.title.clone().unwrap_or_else(|| "New thread".into()),
                        status,
                        unseen,
                        current: self.active.as_ref() == Some(&t.id),
                    })
                }));
            }
        }
        sessions
    }

    /// Every project, each followed by its checkouts (the main branch, then linked worktrees),
    /// grouped as the sidebar groups them, for the switcher.
    pub(crate) fn switcher_entries(&self) -> Vec<crate::switcher::Entry> {
        use crate::switcher::{Entry, EntryKind};
        let active = self.active_project().map(|p| p.path.clone());
        let mut entries = Vec::new();
        for (project, trees) in self.sidebar_groups() {
            entries.push(Entry {
                kind: EntryKind::Project,
                id: project.id.clone(),
                project_id: project.id.clone(),
                title: project.name.clone(),
                detail: display_path(&project.path, &self.home),
                project_name: project.name.clone(),
                path: None,
                icon: IconName::Folder,
                status: CheckoutStatus::Clean,
                current: false,
            });
            entries.extend(trees.iter().map(|tree| {
                let (icon, label) = tree.sidebar_entry(&project.path);
                Entry {
                    kind: EntryKind::Checkout,
                    id: tree.path.display().to_string(),
                    project_id: project.id.clone(),
                    title: label,
                    detail: display_path(&tree.path, &self.home),
                    project_name: project.name.clone(),
                    path: Some(tree.path.clone()),
                    icon,
                    status: tree.status,
                    current: active.as_ref() == Some(&tree.path),
                }
            }));
        }
        entries
    }

    pub(crate) fn project_by_id(&self, project_id: &str) -> Option<&store::Project> {
        self.state.project(project_id)
    }

    /// The project on show, by id.
    pub(crate) fn active_project_id(&self) -> Option<String> {
        self.active_project().map(|p| p.id.clone())
    }

    // ---------- moving between projects ----------

    /// Opened worktrees keep their own panes and sessions. Show each repository
    /// once, using its main checkout as the header when it is tracked.
    fn sidebar_groups(&self) -> Vec<(&store::Project, Vec<Checkout>)> {
        let mut seen = HashSet::new();
        let mut groups = Vec::new();
        for p in &self.state.projects {
            if seen.contains(&p.path) {
                continue;
            }
            let mut trees = self
                .checkouts
                .get(&p.path)
                .filter(|ts| !ts.is_empty())
                .or_else(|| self.checkouts.values().find(|ts| ts.iter().any(|t| t.path == p.path)))
                .cloned()
                .unwrap_or_else(|| {
                    vec![Checkout { path: p.path.clone(), branch: None, status: CheckoutStatus::Clean }]
                });
            trees.retain(|t| seen.insert(t.path.clone()));
            let header = trees.iter().find_map(|t| self.state.projects.iter().find(|p| p.path == t.path)).unwrap_or(p);
            trees.sort_by_key(|t| t.path != header.path);
            groups.push((header, trees));
        }
        self.gather_ecosystems(groups)
    }

    fn scroll_to_project(&self, project_id: &str) {
        if let Some(project) = self.state.project(project_id)
            && let Some(ix) =
                self.sidebar_groups().iter().position(|(_, trees)| trees.iter().any(|t| t.path == project.path))
        {
            self.sidebar_scroll.scroll_to_item(ix);
        }
    }

    /// Show the project as it was left: the thread its agent tab last showed, with its panes
    /// and tabs untouched. A project not opened yet shows its newest thread, or a new one.
    pub(crate) fn open_project(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.project(project_id) else { return };
        self.scroll_to_project(project_id);
        let last_shown = self
            .agents
            .get(project_id)
            .and_then(|a| a.read(cx).thread_id().map(str::to_string))
            .filter(|id| self.state.thread(id).is_some());
        if let (Some(thread_id), Some(panes)) = (last_shown, self.panes.get(project_id).cloned()) {
            self.select_thread(project_id, &thread_id);
            self.save();
            panes.update(cx, |p, cx| p.focus_active(window, cx));
            // Coming back to it by keyboard is looking at it, as a click on its row is.
            self.mark_shown_seen(cx);
            self.maybe_refresh_active_usage(cx);
            cx.notify();
            return;
        }
        match project.threads.iter().find(|t| !t.archived).map(|t| t.id.clone()) {
            Some(thread_id) => self.open_thread(&thread_id, window, cx),
            None => self.new_thread(project_id, window, cx),
        }
    }

    fn select_thread(&mut self, project_id: &str, thread: &str) {
        self.active = Some(thread.to_owned());
        self.state.selected_thread = self.active.clone();
        if let Some(project) = self.state.project(project_id)
            && self.visited_checkouts.last() != Some(&project.path)
        {
            self.visited_checkouts.retain(|path| path != &project.path);
            self.visited_checkouts.push(project.path.clone());
        }
    }

    /// Move by sidebar header, returning to the checkout last used in that repository.
    fn step_project(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let groups = self.sidebar_groups();
        if groups.is_empty() {
            return;
        }
        let current = self
            .active_project()
            .and_then(|p| groups.iter().position(|(_, trees)| trees.iter().any(|tree| tree.path == p.path)));
        let next = current.map_or(0, |i| (i as isize + step).rem_euclid(groups.len() as isize) as usize);
        if current == Some(next) {
            return;
        }
        let (header, trees) = &groups[next];
        let id = self
            .visited_checkouts
            .iter()
            .rev()
            .filter(|path| trees.iter().any(|tree| tree.path == **path))
            .find_map(|path| self.state.projects.iter().find(|p| p.path == *path))
            .unwrap_or(header)
            .id
            .clone();
        self.open_project(&id, window, cx);
    }

    pub(crate) fn open_checkout(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.state.projects.iter().find(|p| p.path == path).map(|p| p.id.clone()) {
            self.open_project(&id, window, cx);
        } else if path.is_dir() {
            self.add_project(path, window, cx);
        }
    }

    /// Follow checkout rows even when a running session temporarily occupies one.
    fn step_checkout(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.active_project() else { return };
        for (_, trees) in self.sidebar_groups() {
            let Some(i) = trees.iter().position(|tree| tree.path == project.path) else { continue };
            if trees.len() > 1 {
                let next = (i as isize + step).rem_euclid(trees.len() as isize) as usize;
                self.open_checkout(&trees[next].path, window, cx);
            }
            return;
        }
    }

    /// A new thread in the project on show: its start screen, with the prompt box focused.
    fn new_thread_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project =
            self.active_project().map(|p| p.id.clone()).or_else(|| self.state.projects.first().map(|p| p.id.clone()));
        if let Some(project) = project {
            // Only the focused start screen consumes the shortcut. Other tabs
            // can still start a thread even when the agent has an unsent draft.
            if let Some(id) = self.panes.get(&project).and_then(|p| p.read(cx).active_thread_id(cx))
                && self.threads.get(&id).is_some_and(|t| t.read(cx).is_fresh())
            {
                return;
            }
            self.new_thread(&project, window, cx);
        }
    }

    /// The active project's changes, created (and first read) on demand.
    fn project_changes(&mut self, cx: &mut Context<Self>) -> Option<Entity<ProjectChanges>> {
        let project = self.active_project()?.clone();
        if let Some(changes) = self.changes.get(&project.id) {
            return Some(changes.clone());
        }
        let changes = cx.new(|cx| ProjectChanges::new(project.path.clone(), cx));
        self._subscriptions.push(cx.observe(&changes, |_, _, cx| cx.notify()));
        self.changes.insert(project.id.clone(), changes.clone());
        Some(changes)
    }

    fn review_account(&self, cx: &App) -> (AgentKind, Option<PathBuf>) {
        let Some(thread) = self.active_thread() else { return (AgentKind::Claude, crate::helper::default_dir(cx)) };
        let t = thread.read(cx);
        (t.agent_kind, self.accounts.get(&t.account_id).and_then(|account| account.config_path(&self.home)))
    }

    fn review_summarizer(&self, agent: AgentKind, dir: Option<PathBuf>, cx: &App) -> Summarizer {
        if self.no_summaries {
            return Summarizer::Off;
        }
        crate::helper::target_if_allowed(crate::helper::Job::Changes, agent, dir, cx)
            .map_or(Summarizer::Off, Summarizer::Model)
    }

    /// Show the review tab with summaries being written: just `path`, if given, or every file.
    fn open_review(&mut self, path: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(changes) = self.project_changes(cx) else { return };
        let account = self.review_account(cx);
        let summarizer = self.review_summarizer(account.0, account.1.clone(), cx);
        let requests = self.active_thread().map(|t| t.read(cx).recent_requests(3)).unwrap_or_default();
        changes.update(cx, |c, cx| {
            c.review_account = account;
            // Focus first, so turning summaries on doesn't start on every file.
            c.set_focus(path, cx);
            c.set_auto_summarize(Some((summarizer, requests)), cx);
            c.refresh(cx);
        });
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        if let Some(panes) = self.project_panes(&project_id, None, window, cx) {
            panes.update(cx, |p, cx| p.show_review(window, cx));
        }
        cx.notify();
    }

    /// A pull request's file in the review modal: its diff and summary, with Previous and Next
    /// file.
    fn open_pr_file(
        &mut self,
        project_id: &str,
        root: std::path::PathBuf,
        file: crate::github_view::ExpandFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = format!("{project_id}#{}", file.number);
        let changes = match self.pr_changes.get(&key) {
            Some(changes) => {
                changes.update(cx, |c, cx| c.set_patch(&file.patch, cx));
                changes.clone()
            }
            None => {
                let changes = cx.new(|cx| ProjectChanges::from_fixed_patch(root, &file.patch, cx));
                self.pr_changes.insert(key, changes.clone());
                changes
            }
        };
        let (agent, dir) = self.review_account(cx);
        let summarizer = self.review_summarizer(agent, dir, cx);
        changes.update(cx, |c, cx| {
            // Focus first, so only this file is summarized.
            c.set_focus(Some(file.path.clone()), cx);
            c.set_auto_summarize(Some((summarizer, vec![file.context.clone()])), cx);
        });
        let view = cx.new(|cx| ReviewView::with_navigator(changes, self.no_summaries, cx));
        Self::open_diff_dialog(view, format!("Pull request #{}", file.number).into(), window, cx);
    }

    /// A dialog as big as the window allows, with a diff in it.
    fn open_diff_dialog(view: Entity<ReviewView>, title: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, window, cx| {
            use gpui_kit::component::ActiveTheme as _;
            let size = window.viewport_size();
            // As tall as the window allows: the same gap above as the dialog keeps below.
            let gap = cx.theme().spacing_tokens().lg;
            dialog
                .w((size.width * 0.9).min(px(1600.)))
                .margin_top(gap)
                .h(size.height - gap * 2.)
                .title(title.clone())
                .child(div().size_full().rounded_md().overflow_hidden().child(shown.clone()))
        });
        view.update(cx, |v, cx| v.focus(window, cx));
    }

    /// Bring the project's agent to the front from wherever focus is (a terminal, the GitHub
    /// tab, another split) and put the caret in its prompt box. A closed agent opens again in
    /// a tab of its own; a project with no thread to show starts one.
    fn focus_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project_id) = self.active_project_id() {
            self.focus_project_agent(&project_id, window, cx);
        }
    }

    /// [`Self::focus_agent`] for `project_id`'s agent. Gives its thread.
    fn focus_project_agent(
        &mut self,
        project_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ThreadView>> {
        let shown = self
            .agents
            .get(project_id)
            .and_then(|a| a.read(cx).thread_id().map(str::to_string))
            .or_else(|| self.active.clone())
            .filter(|id| self.state.thread(id).is_some_and(|(p, _)| p.id == project_id));
        match shown {
            Some(thread_id) => self.open_thread(&thread_id, window, cx),
            None => self.new_thread(project_id, window, cx),
        }
        self.active_thread().filter(|_| self.active_project_id().as_deref() == Some(project_id))
    }

    /// Put `text` in `project_id`'s agent's prompt box as a chip reading `label`, for the next
    /// message to carry (the review's comments, say), and focus it.
    fn quote_to_agent(
        &mut self,
        project_id: &str,
        icon: gpui_kit::assets::IconName,
        label: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.focus_project_agent(project_id, window, cx) else { return };
        thread.update(cx, |t, cx| t.add_quote(icon, label, text, window, cx));
    }

    /// Show the project's GitHub tab.
    fn open_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        if let Some(panes) = self.project_panes(&project_id, None, window, cx) {
            panes.update(cx, |p, cx| p.show_github(window, cx));
        }
        self.sync_github_polling(cx);
        cx.notify();
    }

    /// Keep only the GitHub tab currently on screen in a focused window polling git and GitHub.
    fn sync_github_polling(&self, cx: &mut App) {
        let shown = self
            .window_active
            .then(|| {
                let project = self.active_project_id()?;
                let panes = self.panes.get(&project)?;
                panes.read(cx).shows_github().then_some(project)
            })
            .flatten();
        self.sync_ecosystem_polling(cx);
        for (id, github) in &self.githubs {
            let visible = shown.as_deref() == Some(id.as_str());
            if github.read(cx).is_visible() != visible {
                github.update(cx, |g, cx| g.set_visible(visible, cx));
            }
        }
    }

    /// Show the project's notes tab.
    fn open_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project_id) = self.active_project().map(|p| p.id.clone()) else { return };
        self.open_project_notes(&project_id, window, cx);
    }

    /// Show the usage history, in a modal over 80% of the window.
    fn open_usage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        const COVERAGE: f32 = 0.8;
        self.close_hover_overlay(cx);
        let Some(view) = crate::usage_view::shared(cx) else { return };
        let shown = view.clone();
        window.open_dialog(cx, move |dialog, window, _| {
            // Asked for on every frame, so it follows the window's size.
            let size = window.viewport_size().map(|side| side * COVERAGE);
            // Enter is the view's, as in the switcher.
            dialog.centered().w(size.width).h(size.height).p_0().on_ok(|_, _, _| false).child(
                // Inside the dialog's border.
                div().w_full().h(size.height - px(2.)).child(shown.clone()),
            )
        });
        view.update(cx, |v, cx| v.shown(window, cx));
    }

    fn open_project_notes(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panes) = self.project_panes(project_id, None, window, cx) {
            panes.update(cx, |p, cx| p.show_notes(window, cx));
        }
        cx.notify();
    }

    /// A thread's shell command opened pull requests: track the ones on other repositories in its
    /// project, as if Claude had called `pr_track` (which it may well do too; the same link is one
    /// PR).
    fn track_prs(&mut self, thread_id: &str, event: &ThreadOpenedPrs, cx: &mut Context<Self>) {
        let Some((project, _)) = self.state.thread(thread_id) else { return };
        let (id, name, path) = (project.id.clone(), project.name.clone(), project.path.clone());
        let (branch, commit) = crate::notes::git_state(event.folder.as_deref().unwrap_or(&path));
        let prompt = crate::notes::prompts_in(&self.paths.transcript(thread_id));
        let source = crate::notes::Source { thread: Some(thread_id.to_string()), prompt, branch, commit };
        // The project's own repository's pull requests are on its Pull requests page already.
        let own = self.githubs.get(&id).and_then(|g| g.read(cx).repo());
        let prs: Vec<crate::tracked::TrackedPr> = event
            .urls
            .iter()
            .filter_map(|url| crate::tracked::TrackedPr::new(url, crate::notes::Author::Agent))
            .filter(|pr| {
                pr.forge != crate::tracked::Forge::GitHub
                    || own.as_ref().is_none_or(|r| !r.eq_ignore_ascii_case(&pr.repo))
            })
            .map(|mut pr| {
                pr.folder = event.folder.clone();
                pr.source = Some(source.clone());
                pr
            })
            .collect();
        let github = event
            .urls
            .iter()
            .any(|url| crate::tracked::parse_url(url).is_some_and(|l| l.forge == crate::tracked::Forge::GitHub));
        if github && !self.state.watches.contains_key(thread_id) {
            let hint = "Type /watch to have this thread fix what fails or gets commented on in the pull request.";
            if let Some(thread) = self.threads.get(thread_id).cloned() {
                thread.update(cx, |t, cx| t.tell(hint.into(), cx));
            }
        }
        self.notes.update(cx, |n, cx| {
            n.edit(
                &id,
                &name,
                &path,
                |book| {
                    for pr in prs {
                        book.track(pr);
                    }
                },
                cx,
            )
        });
    }

    /// A project was added: bring back the notes left when a project in the same folder was
    /// removed.
    fn bring_back_notes(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(project) = self.state.project(project_id) else { return };
        let (name, path) = (project.name.clone(), project.path.clone());
        let live: Vec<String> = self.state.projects.iter().map(|p| p.id.clone()).collect();
        let live: Vec<&str> = live.iter().map(String::as_str).collect();
        self.notes.update(cx, |n, cx| n.reattach(project_id, &name, &path, &live, cx));
    }

    /// Every project: its id, name and folder.
    pub(crate) fn project_list(&self) -> Vec<(String, String, PathBuf)> {
        self.state.projects.iter().map(|p| (p.id.clone(), p.name.clone(), p.path.clone())).collect()
    }

    /// A thread's title, if it still exists.
    pub(crate) fn thread_title(&self, thread_id: &str) -> Option<String> {
        self.state.thread(thread_id).map(|(_, meta)| meta.title.clone().unwrap_or_else(|| "New thread".into()))
    }

    /// The thread the project's agent tab shows.
    pub(crate) fn shown_thread(&self, project_id: &str, cx: &App) -> Option<String> {
        self.agents.get(project_id).and_then(|a| a.read(cx).thread_id().map(str::to_string))
    }

    /// Open a thread at the user's `prompt`th message (its end when unknown).
    fn open_thread_at(&mut self, thread_id: &str, prompt: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.thread(thread_id).is_none() {
            return;
        }
        self.open_thread(thread_id, window, cx);
        if let (Some(prompt), Some(thread)) = (prompt, self.threads.get(thread_id).cloned()) {
            thread.update(cx, |t, cx| t.reveal_prompt(prompt, cx));
        }
    }

    /// Start a thread for a note: a new thread with the note in its prompt box, ready to send,
    /// and the note marked in progress.
    fn work_on_note(&mut self, project_id: &str, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.state.project(project_id) else { return };
        let (name, path) = (project.name.clone(), project.path.clone());
        let Some(note) = self.notes.read(cx).book(project_id).and_then(|b| b.get(number)).cloned() else { return };
        let Some(thread_id) = self.state.new_thread(project_id) else { return };
        self.open_thread(&thread_id, window, cx);
        let prompt = crate::notes::work_prompt(&note);
        if let Some(thread) = self.threads.get(&thread_id).cloned() {
            thread.update(cx, |t, cx| t.set_prompt(&prompt, window, cx));
        }
        let id = thread_id.clone();
        self.notes.update(cx, |n, cx| {
            n.edit(
                project_id,
                &name,
                &path,
                |book| {
                    if let Some(note) = book.get_mut(number) {
                        note.status = crate::notes::NoteStatus::Doing;
                        note.work_thread = Some(id);
                        note.updated = store::now();
                    }
                },
                cx,
            )
        });
    }

    /// A project's panes, restored from its saved layout on first use. `start` is the thread
    /// to show in the agent tab.
    fn project_panes(
        &mut self,
        project_id: &str,
        start: Option<(String, Entity<ThreadView>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Panes>> {
        if let Some(panes) = self.panes.get(project_id) {
            return Some(panes.clone());
        }
        let project = self.state.project(project_id)?.clone();
        let changes = self
            .changes
            .entry(project.id.clone())
            .or_insert_with(|| cx.new(|cx| ProjectChanges::new(project.path.clone(), cx)))
            .clone();
        let no_summaries = self.no_summaries;
        let review = match self.reviews.get(&project.id) {
            Some(review) => review.clone(),
            None => {
                let review = cx.new(|cx| ReviewView::new(changes.clone(), no_summaries, cx));
                let review_project = project.id.clone();
                self._subscriptions.push(cx.subscribe_in(
                    &review,
                    window,
                    move |this, _, event: &ReviewEvent, window, cx| match event {
                        ReviewEvent::SendToThread { label, text } => this.quote_to_agent(
                            &review_project,
                            gpui_kit::assets::IconName::FileDiff,
                            label.clone(),
                            text.clone(),
                            window,
                            cx,
                        ),
                    },
                ));
                self.reviews.insert(project.id.clone(), review.clone());
                review
            }
        };
        let (workspace, store) = (cx.entity().downgrade(), self.notes.clone());
        let prs = cx.new(|cx| {
            PrsView::new(
                store,
                workspace,
                project.id.clone(),
                project.name.clone(),
                project.path.clone(),
                no_summaries,
                cx,
            )
        });
        self._subscriptions.push(cx.subscribe_in(&prs, window, |this, _, event: &PrsEvent, window, cx| match event {
            PrsEvent::OpenThread { thread, prompt } => this.open_thread_at(thread, *prompt, window, cx),
        }));
        self.prs_views.insert(project.id.clone(), prs.clone());
        let github = cx.new(|cx| {
            GitHubView::new(
                project.path.clone(),
                prs,
                project.github_account.clone(),
                project.github_merge_method,
                project.github_pull_after_merge,
                window,
                cx,
            )
        });
        let github_project = project.id.clone();
        let github_root = project.path.clone();
        self._subscriptions.push(cx.subscribe_in(&github, window, move |this, _, event: &GitHubEvent, window, cx| {
            match event {
                GitHubEvent::AccountChosen(login) => {
                    if let Some(project) = this.state.project_mut(&github_project) {
                        project.github_account = login.clone();
                    }
                    this.save();
                }
                GitHubEvent::MergeMethodChosen(method) => {
                    if let Some(project) = this.state.project_mut(&github_project) {
                        project.github_merge_method = Some(*method);
                    }
                    this.save();
                }
                GitHubEvent::PullAfterMergeChosen(on) => {
                    if let Some(project) = this.state.project_mut(&github_project) {
                        project.github_pull_after_merge = *on;
                    }
                    this.save();
                }
                GitHubEvent::ExpandFile(file) => {
                    this.open_pr_file(&github_project, github_root.clone(), file.clone(), window, cx)
                }
                GitHubEvent::SendToThread { icon, label, text } => {
                    this.quote_to_agent(&github_project, *icon, label.clone(), text.clone(), window, cx)
                }
            }
        }));
        self.githubs.insert(project.id.clone(), github.clone());
        let workspace = cx.entity().downgrade();
        let store = self.notes.clone();
        let notes = cx.new(|cx| {
            NotesView::new(store, workspace, project.id.clone(), project.name.clone(), project.path.clone(), cx)
        });
        let notes_project = project.id.clone();
        self._subscriptions.push(cx.subscribe_in(&notes, window, move |this, _, event: &NotesEvent, window, cx| {
            match event {
                NotesEvent::OpenThread { thread, prompt } => this.open_thread_at(thread, *prompt, window, cx),
                NotesEvent::WorkOn(number) => this.work_on_note(&notes_project, *number, window, cx),
            }
        }));
        self.notes_views.insert(project.id.clone(), notes.clone());
        let agent = cx.new(|cx| AgentSlot::new(project.path.clone(), changes.clone(), cx));
        self._subscriptions.push(cx.subscribe_in(&agent, window, |this, _, event: &AgentSlotEvent, window, cx| {
            match event {
                AgentSlotEvent::OpenReview(path) => this.open_review(path.clone(), window, cx),
                AgentSlotEvent::Commit => this.project_dialog(ProjectPage::Commit, window, cx),
                AgentSlotEvent::PullRequest => this.project_dialog(ProjectPage::PullRequest, window, cx),
                AgentSlotEvent::RefreshUsage => this.refresh_active_usage(true, cx),
            }
        }));
        self._subscriptions.push(cx.observe(&agent, |_, _, cx| cx.notify()));
        self.agents.insert(project.id.clone(), agent.clone());
        let shell = self.shell.clone();
        let area = project.area_layout();
        let ecosystem = self.ecosystem_for(project_id).map(|id| self.ecosystem_page(&id, window, cx));
        let panes = cx.new(|cx| {
            Panes::new(
                project.path.clone(),
                area.as_ref(),
                agent,
                review,
                github,
                notes,
                ecosystem,
                Start { thread: start, terminal: false },
                shell,
                window,
                cx,
            )
        });
        let id = project.id.clone();
        self._subscriptions.push(cx.subscribe_in(&panes, window, move |this, panes, event: &PaneEvent, window, cx| {
            match event {
                PaneEvent::LayoutChanged => {
                    let layout = panes.read(cx).snapshot(cx);
                    if let Some(project) = this.state.project_mut(&id) {
                        project.area = layout;
                        project.layout = None;
                    }
                    // The agent's tab may have come on show.
                    this.mark_shown_seen(cx);
                    this.save();
                }
                PaneEvent::ThreadFocused(thread) => {
                    this.select_thread(&id, thread);
                    this.mark_shown_seen(cx);
                    this.sync_github_polling(cx);
                    this.save();
                    cx.notify();
                }
                PaneEvent::ReviewClosed => {
                    if let Some(changes) = this.changes.get(&id).cloned() {
                        changes.update(cx, |c, cx| c.set_auto_summarize(None, cx));
                    }
                }
                PaneEvent::SendToAgent { label, text } => this.quote_to_agent(
                    &id,
                    gpui_kit::assets::IconName::SquareTerminal,
                    label.clone(),
                    text.clone(),
                    window,
                    cx,
                ),
            }
        }));
        self._subscriptions.push(cx.observe(&changes, |_, _, cx| cx.notify()));
        self._subscriptions.push(cx.observe(&panes, |this, _, cx| {
            this.sync_github_polling(cx);
            cx.notify();
        }));
        if let (Some(text), Some(term)) = (self.type_text.take(), panes.read(cx).any_terminal()) {
            term.update(cx, |t, _| t.type_text(&text.replace("\\r", "\r")));
        }
        self.panes.insert(project.id.clone(), panes.clone());
        Some(panes)
    }

    /// Record every open layout, with each terminal's current directory.
    pub fn save_layouts(&mut self, cx: &mut Context<Self>) {
        let layouts: Vec<_> = self.panes.iter().map(|(id, panes)| (id.clone(), panes.read(cx).snapshot(cx))).collect();
        for (id, layout) in layouts {
            if let Some(project) = self.state.project_mut(&id) {
                project.area = layout;
                project.layout = None;
            }
        }
        self.save();
    }

    // ---------- rendering ----------

    fn provider_mark(id: String, agent: AgentKind, tint: Hsla, bright: bool) -> impl IntoElement + Styled {
        div()
            .id(SharedString::from(id))
            .test_support()
            .flex_none()
            .size(px(MARK_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(agent.label()).build(window, cx))
            .child(
                img(crate::agent_icon::icon(agent, tint))
                    .size(px(MARK_SIZE))
                    .opacity(if bright { 1.0 } else { 0.52 })
                    .flex_none()
                    .object_fit(ObjectFit::Contain),
            )
    }

    fn idle_provider(&self, project: &store::Project, cx: &App) -> Option<AgentKind> {
        let shown = self.agents.get(&project.id).and_then(|slot| slot.read(cx).thread_id());
        project
            .threads
            .iter()
            .filter(|t| !t.archived && t.unseen.is_none())
            .filter_map(|t| {
                let thread = self.threads.get(&t.id)?.read(cx);
                (thread.status == Status::Idle && thread.has_agent()).then_some((t, thread.agent_kind))
            })
            .max_by_key(|(t, _)| (shown == Some(t.id.as_str()), t.updated_at))
            .map(|(_, agent)| agent)
    }

    fn thread_row(
        &self,
        meta: &store::ThreadMeta,
        checkout: Option<(&Checkout, &Path)>,
        hover_bg: Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, fg) = (theme.muted_foreground, theme.foreground);
        let (waiting, done, stopped) = (theme.warning, theme.success, theme.danger);
        let selected_bg = theme.selection;
        let workspace = cx.entity();
        let active = &self.active;
        let renaming = &self.renaming;
        let id = meta.id.clone();
        let status = self.threads.get(&meta.id).map(|t| t.read(cx).status).unwrap_or(Status::Idle);
        // Not looked at since it asked something (?), finished (✓) or stopped on a problem
        // (!): the row is outlined in the mark's colour and its title bold, with the mark
        // where the waiting dot would be.
        let unseen = meta.unseen.as_ref().map(|a| a.kind);
        let unseen_mark = unseen.map(|kind| match kind {
            AttentionKind::Finished => (IconName::CircleCheck, done, "Finished, not looked at yet"),
            AttentionKind::Stopped => (IconName::CircleAlert, stopped, "Stopped on a problem, not looked at yet"),
            _ => (IconName::CircleQuestionMark, waiting, "Waiting for you, not looked at yet"),
        });
        let dot = (status == Status::AwaitingApproval && unseen.is_none()).then_some(waiting);
        let tint = if meta.archived { muted } else { fg };
        let running = status == Status::Running;
        let phase = if running {
            crate::working::phase(window, cx, false)
        } else if checkout.is_some() && unseen.is_some() {
            crate::working::sidebar_phase(window, cx)
        } else {
            0
        };
        // The mark keeps the accent and fades to half on the off beat (`bright`).
        let bright = !running || phase.is_multiple_of(2);
        let tint = if running { cx.theme().primary } else { tint };
        let selected = active.as_deref() == Some(meta.id.as_str());
        let editing = renaming
            .as_ref()
            .filter(|(target, _)| matches!(target, RenameTarget::Thread(id) if *id == meta.id))
            .map(|(_, input)| input.clone());
        let title = meta.title.as_deref().unwrap_or("New thread");
        let entry = checkout.map(|(tree, root)| {
            let (icon, branch) = tree.sidebar_entry(root);
            let tip = format!("{branch} · {title}\n{}", display_path(&tree.path, &self.home));
            (icon, branch, tip)
        });
        let alert = unseen.map(|kind| kind.title(meta.agent.label()));
        let text = match &entry {
            Some((_, branch, _)) if crate::working::show_checkout(phase) => branch.as_str(),
            Some(_) => alert.as_deref().unwrap_or(title),
            _ => title,
        };
        let label = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_sm()
            .text_color(if meta.archived { muted } else { fg })
            .when(unseen.is_some(), |el| el.font_weight(FontWeight::SEMIBOLD))
            .child(text.to_owned());
        let menu = {
            let (workspace, id, archived) = (workspace, meta.id.clone(), meta.archived);
            move |menu: gpui_kit::component::menu::PopupMenu, window: &mut Window, menu_cx: &mut Context<_>| {
                let menu_entity = menu_cx.entity();
                workspace.update(menu_cx, |w, cx| w.watch_sidebar_menu(&menu_entity, window, cx));
                let (w1, w2, w3) = (workspace.clone(), workspace.clone(), workspace.clone());
                let (i1, i2, i3) = (id.clone(), id.clone(), id.clone());
                menu.item(
                    PopupMenuItem::new("Rename")
                        .on_click(move |_, window, cx| w1.update(cx, |w, cx| w.start_rename(&i1, window, cx))),
                )
                .item(
                    PopupMenuItem::new(if archived { "Unarchive" } else { "Archive" }).on_click(
                        move |_, window, cx| w2.update(cx, |w, cx| w.set_archived(&i2, !archived, window, cx)),
                    ),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Delete…")
                        .on_click(move |_, window, cx| w3.update(cx, |w, cx| w.confirm_delete_thread(&i3, window, cx))),
                )
            }
        };
        h_flex()
            .id(SharedString::from(format!("thread-{}", meta.id)))
            .test_support()
            .gap_2()
            .mx_2()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            // Every row has the border, so outlining one doesn't shift its text.
            .border_1()
            .border_color(unseen_mark.map_or(transparent_black(), |(_, color, _)| color.opacity(0.8)))
            .map(|el| if selected { el.bg(selected_bg) } else { el.hover(|el| el.bg(hover_bg)) })
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // A double click renames, as in a file manager.
                if event.click_count() >= 2 {
                    this.start_rename(&id, window, cx);
                } else {
                    this.open_thread(&id, window, cx);
                }
            }))
            .when_some(entry, |el, (icon, _, tip)| {
                el.child(Icon::new(icon).xsmall()).tooltip(move |window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
            })
            .map(|el| match editing {
                Some(input) => el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .capture_action(cx.listener(|this, _: &gpui_kit::component::input::Escape, _, cx| {
                            this.finish_rename(false, cx);
                            cx.stop_propagation();
                        }))
                        .child(Input::new(&input).xsmall())
                        .child(crate::caret::overlay(&input)),
                ),
                None => el.child(label),
            })
            .when_some(self.council_status(&meta.id, cx), |el, status| {
                el.child(div().flex_none().text_xs().text_color(waiting).child(status))
            })
            .when_some(dot, |el, color| el.child(div().size_2().rounded_full().bg(color)))
            .when_some(unseen_mark, |el, (icon, color, tip)| {
                el.child(
                    div()
                        .id(SharedString::from(format!("thread-unseen-{}", meta.id)))
                        .debug_selector({
                            let id = meta.id.clone();
                            move || format!("thread-unseen-{id}")
                        })
                        .flex_none()
                        .child(Icon::new(icon).small().text_color(color))
                        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)),
                )
            })
            .child(
                Self::provider_mark(format!("thread-agent-{}", meta.id), meta.agent, tint, bright)
                    .when(meta.archived, |el| el.opacity(0.6)),
            )
            .context_menu(menu)
            .into_any_element()
    }

    pub(crate) fn recent_threads(
        &self,
        current: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (project, _) = self.state.thread(current)?;
        let (muted, hover_bg) = (cx.theme().muted_foreground, cx.theme().secondary);
        let toggle_id = project.id.clone();
        let history_id = project.id.clone();
        let showing_archived = self.show_archived.contains(&project.id);
        let archived: Vec<_> = project.threads.iter().filter(|t| t.archived && t.id != current).collect();
        let archived_rows = archived
            .iter()
            .filter(|_| showing_archived)
            .map(|t| self.thread_row(t, None, hover_bg, window, cx))
            .collect::<Vec<_>>();
        let (shown, history) = store::recent_threads(&project.threads, Some(current));
        let history = history.len();
        let open = shown.into_iter().map(|t| self.thread_row(t, None, hover_bg, window, cx)).collect::<Vec<_>>();
        if open.is_empty() && archived.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .mt_3()
                .when(!open.is_empty(), |el| {
                    el.child(div().px_4().pb_1().text_xs().text_color(muted).child("Recent sessions"))
                })
                .children(open)
                .when(history > 0, |el| {
                    el.child(
                        h_flex()
                            .id(SharedString::from(format!("history-{}", project.id)))
                            .test_support()
                            .gap_1p5()
                            .mx_2()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .text_xs()
                            .text_color(muted)
                            .cursor_pointer()
                            .hover(|el| el.bg(hover_bg))
                            .child(gpui_kit::component::Icon::new(IconName::Clock).xsmall())
                            .child(div().flex_1().child("View more"))
                            .child(format!("{history} more"))
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.open_history(&history_id, window, cx)),
                            ),
                    )
                })
                .when(!archived.is_empty(), |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("archived-{}", project.id)))
                            .test_support()
                            .mx_2()
                            .px_2()
                            .py_0p5()
                            .text_xs()
                            .text_color(muted)
                            .cursor_pointer()
                            .child(format!(
                                "{} Archived ({})",
                                if showing_archived { "▾" } else { "▸" },
                                archived.len()
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.show_archived.remove(&toggle_id) {
                                    this.show_archived.insert(toggle_id.clone());
                                }
                                cx.notify();
                            })),
                    )
                })
                .children(archived_rows)
                .into_any_element(),
        )
    }

    fn sidebar(&self, overlay: bool, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let app_menu = {
            let workspace = cx.entity();
            Button::new("app-menu").ghost().small().icon(IconName::Menu).tooltip("Menu").dropdown_menu(
                move |menu, window, menu_cx| {
                    let menu_entity = menu_cx.entity();
                    workspace.update(menu_cx, |w, cx| w.watch_sidebar_menu(&menu_entity, window, cx));
                    let (w1, w2) = (workspace.clone(), workspace.clone());
                    // The actions are there for their keys; the clicks do the work.
                    menu.item(
                        PopupMenuItem::new("Settings")
                            .icon(IconName::Settings)
                            .action(Box::new(OpenSettings))
                            .on_click(move |_, window, cx| w1.update(cx, |w, cx| w.open_settings(window, cx))),
                    )
                    .item(
                        PopupMenuItem::new("Usage history")
                            .icon(IconName::ChartColumn)
                            .action(Box::new(OpenUsage))
                            .on_click(move |_, window, cx| w2.update(cx, |w, cx| w.open_usage(window, cx))),
                    )
                },
            )
        };
        let update_button = self.available_update.as_ref().map(|update| {
            Button::new("update-button")
                .ghost()
                .small()
                .child(Icon::new(IconName::CircleArrowUp).small().text_color(cx.theme().primary))
                .tooltip(update.tooltip())
                .on_click(cx.listener(|this, _, window, cx| this.open_update_modal(window, cx)))
        });
        let theme = cx.theme();
        let (muted, accent_bg, fg) =
            (theme.sidebar_foreground.opacity(0.6), theme.sidebar_accent, theme.sidebar_foreground);

        // Floating over the content, the sidebar paints opaque so text behind it doesn't bleed through.
        let alpha = if overlay { 1.0 } else { crate::settings::sidebar_alpha(cx) };
        let sidebar_bg = theme.sidebar.opacity(alpha);
        // The selected thread is tinted like selected text, with the theme's accent. A hovered row
        // is a faint card like the status column's sections; on a light theme a card reads
        // lighter than a see-through frame, so it is shaded with the ink instead.
        let selected_bg = theme.selection;
        let card_alpha = if overlay { 0.5 } else { crate::settings::card_alpha(cx) };
        let hover_bg = if theme.is_dark() { accent_bg.opacity(card_alpha * 0.6) } else { fg.opacity(0.06) };

        let workspace = cx.entity();
        let renaming = self.renaming.clone();

        let mut projects = Vec::new();
        let mut ecosystem_above: Option<String> = None;
        let active_path = self.active_project().map(|p| &p.path);
        for (project, trees) in self.sidebar_groups() {
            let mut project_id = project.id.clone();
            let mut open = Vec::new();
            for tree in &trees {
                let known = self.state.projects.iter().find(|p| p.path == tree.path);
                let selected = active_path == Some(&tree.path);
                if selected && let Some(p) = known {
                    project_id = p.id.clone();
                }
                // Give unseen requests the branch row, even if another session is running.
                let combined = known.and_then(|p| {
                    let status = |t: &store::ThreadMeta| self.threads.get(&t.id).map(|v| v.read(cx).status);
                    let mut sessions = p.threads.iter().filter(|t| !t.archived);
                    sessions
                        .clone()
                        .find(|t| t.unseen.as_ref().is_some_and(|a| a.kind.is_waiting()))
                        .or_else(|| sessions.clone().find(|t| t.unseen.is_some()))
                        .or_else(|| {
                            sessions.clone().find(|t| {
                                self.active.as_ref() == Some(&t.id) && status(t).is_some_and(|s| s != Status::Idle)
                            })
                        })
                        .or_else(|| sessions.find(|t| status(t) == Some(Status::Running)))
                });
                if let Some(t) = combined {
                    open.push(self.thread_row(t, Some((tree, &project.path)), hover_bg, window, cx));
                } else {
                    let path = tree.path.clone();
                    let tip = display_path(&path, &self.home);
                    let (icon, label) = tree.sidebar_entry(&project.path);
                    let provider = known.and_then(|p| self.idle_provider(p, cx));
                    let row = h_flex()
                        .id(SharedString::from(format!("checkout-{}", path.display())))
                        .test_support()
                        .mx_2()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_sm()
                        .text_color(if selected { fg } else { muted })
                        .map(|el| if selected { el.bg(selected_bg) } else { el.hover(|el| el.bg(hover_bg)) })
                        .child(Icon::new(icon).xsmall().map(|icon| match tree.indicator(selected) {
                            CheckoutStatus::Clean => icon,
                            CheckoutStatus::Dirty => icon.text_color(cx.theme().danger),
                            CheckoutStatus::Unpushed => icon.text_color(cx.theme().warning),
                        }))
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .when_some(provider, |row, agent| {
                            row.child(Self::provider_mark(
                                format!("checkout-agent-{}", path.display()),
                                agent,
                                fg,
                                true,
                            ))
                        })
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_checkout(&path, window, cx);
                        }));
                    open.push(row.into_any_element());
                }
                if let Some(p) = known {
                    for t in &p.threads {
                        if !t.archived
                            && combined.is_none_or(|session| session.id != t.id)
                            // Additional alerts take the branch row as earlier ones are seen.
                            && (matches!(&renaming, Some((RenameTarget::Thread(id), _)) if id == &t.id)
                                || (t.unseen.is_none()
                                    && self.threads.get(&t.id).is_some_and(|v| v.read(cx).status != Status::Idle)))
                        {
                            open.push(self.thread_row(t, None, hover_bg, window, cx));
                        }
                    }
                }
            }
            let image_choices = self.image_choices(&project.id, cx);
            let editing_project = renaming
                .as_ref()
                .filter(|(target, _)| matches!(target, RenameTarget::Project(id) if *id == project.id))
                .map(|(_, input)| input.clone());
            let header_menu = {
                let (workspace, id) = (workspace.clone(), project.id.clone());
                let selected = project_id.clone();
                move |menu: PopupMenu, window: &mut Window, menu_cx: &mut Context<_>| {
                    let menu_entity = menu_cx.entity();
                    workspace.update(menu_cx, |w, cx| w.watch_sidebar_menu(&menu_entity, window, cx));
                    let (w1, w2, w3, w4) = (workspace.clone(), workspace.clone(), workspace.clone(), workspace.clone());
                    let (i1, i2, i3, i4) = (selected.clone(), id.clone(), selected.clone(), id.clone());
                    let menu = menu
                        .item(
                            PopupMenuItem::new("New thread")
                                .on_click(move |_, window, cx| w1.update(cx, |w, cx| w.new_thread(&i1, window, cx))),
                        )
                        .item(PopupMenuItem::new("Notes").on_click(move |_, window, cx| {
                            w3.update(cx, |w, cx| w.open_project_notes(&i3, window, cx))
                        }))
                        .separator()
                        .item(PopupMenuItem::new("Rename").on_click(move |_, window, cx| {
                            w4.update(cx, |w, cx| w.start_rename_project(&i4, window, cx))
                        }));
                    let (owner, project) = (workspace.clone(), selected.clone());
                    let menu = menu.item(PopupMenuItem::new("Project commands…").on_click(move |_, window, cx| {
                        owner.update(cx, |w, cx| w.open_project_dialog(&project, ProjectPage::Commands, window, cx))
                    }));
                    let menu = workspace.read(menu_cx).worktree_items(menu, &selected, &workspace);
                    let menu = workspace.read(menu_cx).ecosystem_items(menu, &selected, &workspace);
                    let (owner, project) = (workspace.clone(), selected.clone());
                    let menu = menu.item(PopupMenuItem::new("Create PR…").on_click(move |_, window, cx| {
                        owner.update(cx, |w, cx| {
                            w.focus_project_agent(&project, window, cx);
                            w.open_project_dialog(&project, ProjectPage::PullRequest, window, cx);
                        })
                    }));
                    image_choices.add_to(menu).separator().item(PopupMenuItem::new("Remove from TJ…").on_click(
                        move |_, window, cx| w2.update(cx, |w, cx| w.confirm_remove_project(&i2, window, cx)),
                    ))
                }
            };
            let notes_id = project_id.clone();
            let pending_notes = self.notes.read(cx).pending(&project_id);
            // The ecosystem's own line is part of its first project's entry, so an entry's place in
            // the list is still its project's place.
            let ecosystem = self.group_ecosystem(&trees).map(str::to_string);
            let ecosystem_line = ecosystem
                .as_deref()
                .filter(|id| ecosystem_above.as_deref() != Some(*id))
                .and_then(|id| self.ecosystem_header(id, fg, cx));
            let grouped = ecosystem.is_some();
            ecosystem_above = ecosystem;
            projects.push(
                v_flex().children(ecosystem_line).child(
                    v_flex()
                        .pb_2()
                        .when(grouped, |el| el.ml_4().border_l_1().border_color(cx.theme().border))
                        .child(
                            h_flex()
                                .id(SharedString::from(format!("project-{}", project.id)))
                                .test_support()
                                .px_4()
                                .pt_2()
                                .pb_1()
                                .gap_2()
                                .child(self.project_avatar(project, 18., cx))
                                .map(|el| match editing_project {
                                    Some(input) => el.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .capture_action(cx.listener(
                                                |this, _: &gpui_kit::component::input::Escape, _, cx| {
                                                    this.finish_rename(false, cx);
                                                    cx.stop_propagation();
                                                },
                                            ))
                                            .child(Input::new(&input).xsmall())
                                            .child(crate::caret::overlay(&input)),
                                    ),
                                    None => el
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_ellipsis()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(muted)
                                                .child(project.name.to_uppercase()),
                                        )
                                        .when(pending_notes > 0, |el| {
                                            el.child(
                                                Button::new(SharedString::from(format!(
                                                    "project-notes-{}",
                                                    project.id
                                                )))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::StickyNote)
                                                .label(pending_notes.to_string())
                                                .tooltip(format!(
                                                    "{pending_notes} note{} to do",
                                                    if pending_notes == 1 { "" } else { "s" }
                                                ))
                                                .on_click(
                                                    cx.listener(move |this, _, window, cx| {
                                                        this.open_project_notes(&notes_id, window, cx)
                                                    }),
                                                ),
                                            )
                                        })
                                        .child(
                                            Button::new(SharedString::from(format!("new-thread-{}", project.id)))
                                                .ghost()
                                                .xsmall()
                                                .label("+")
                                                .tooltip("New thread")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.new_thread(&project_id, window, cx)
                                                })),
                                        ),
                                })
                                .context_menu(header_menu),
                        )
                        .children(open),
                ),
            );
        }

        v_flex()
            .id("sidebar")
            .test_support()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .bg(sidebar_bg)
            .child(
                // "TJ" sits in the middle of the header; the controls and drag areas lie over it.
                div()
                    .relative()
                    .h(px(HEADER_HEIGHT))
                    .flex_none()
                    .child(
                        h_flex()
                            .absolute()
                            .inset_0()
                            .justify_center()
                            .child(div().font_weight(FontWeight::BOLD).text_color(fg).child("TJ")),
                    )
                    .child(
                        h_flex()
                            .absolute()
                            .inset_0()
                            .px_2()
                            .gap_1()
                            .child(
                                Button::new("add-project")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FolderPlus)
                                    .tooltip(crate::keybindings::tooltip("Add project", "add_project", cx))
                                    .on_click(cx.listener(|this, _, window, cx| this.add_project_dialog(window, cx))),
                            )
                            .child(if overlay {
                                div().flex_1().into_any_element()
                            } else {
                                drag_area().into_any_element()
                            })
                            .when_some(update_button, |el, btn| el.child(btn))
                            .child(app_menu),
                    ),
            )
            .child(
                div()
                    .id("projects")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll)
                    .children(projects),
            )
    }

    /// The floating overlay container for a width-hidden sidebar or status column. Starts at the
    /// bottom edge of the top bar's chips (`HEADER_HEIGHT - FLOAT_INSET`) with a transparent
    /// bridge strip on top so moving from the hover button straight or diagonally into the panel
    /// never crosses a gap.
    fn hover_overlay_layer(&self, side: HoverOverlay, inner: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let is_left = side == HoverOverlay::Sidebar;
        let id = if is_left { "sidebar-overlay" } else { "status-overlay" };
        let theme = cx.theme();
        let (border, bg) = (theme.border, theme.sidebar);
        let panel = v_flex()
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .bg(bg)
            .shadow_lg()
            .map(|el| {
                if is_left {
                    el.border_r_1().border_t_1().rounded_tr(px(crate::panes::CONTENT_RADIUS))
                } else {
                    el.border_l_1().border_t_1().rounded_tl(px(crate::panes::CONTENT_RADIUS))
                }
            })
            .border_color(border)
            .child(inner);

        let container = v_flex()
            .id(id)
            .test_support()
            .absolute()
            .top(px(HEADER_HEIGHT - FLOAT_INSET))
            .bottom_0()
            .map(|el| {
                if is_left {
                    el.left_0().w(px(SIDEBAR_WIDTH))
                } else {
                    el.right_0().w(px(crate::agent_slot::STATUS_WIDTH))
                }
            })
            .pt(px(FLOAT_INSET))
            .occlude()
            .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
            .on_hover(cx.listener(move |this, hovered, window, cx| {
                this.on_overlay_hover(side, *hovered, window, cx);
            }))
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                if this.hover_overlay == Some(side) && this.hovered_trigger != Some(side) && !this.overlay_pinned(side)
                {
                    this.close_hover_overlay(cx);
                }
            }))
            .child(panel);

        deferred(container).with_priority(10).into_any_element()
    }

    /// The top bar: `[badge] Project / Thread title`, like T3 Code, then the pane actions.
    fn content_header(&self, layout: ChromeLayout, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (waiting, muted, fg) = (theme.warning, theme.muted_foreground, theme.foreground);
        let (tab, tab_fg, shown) = (theme.tab, theme.tab_foreground, theme.tab_active);
        let thread = self.active_thread().map(|t| t.read(cx));
        let title = thread.and_then(|t| t.title.clone()).unwrap_or_else(|| "New thread".into());
        // Work in progress shows in the sidebar and the composer; only a question for the user
        // shows up here.
        let status = match thread.map(|t| t.status) {
            Some(Status::AwaitingApproval) => "Waiting for you",
            _ => "",
        };
        let project_name = self.active_project().map(|p| p.name.clone());
        let avatar = |size: f32| {
            self.active_project().map(|p| {
                let choices = self.image_choices(&p.id, cx);
                div()
                    .id("header-project-image")
                    .flex_none()
                    .child(self.project_avatar(p, size, cx))
                    .context_menu(move |menu, _, _| choices.add_to(menu))
                    .into_any_element()
            })
        };
        let panes = self.active_project().and_then(|p| self.panes.get(&p.id)).cloned();
        let has_panes = panes.is_some();
        // The tabs are the top bar's, each titled after its focused pane.
        let tabs = panes.as_ref().and_then(|panes| panes.read(cx).header_tabs(panes.clone(), avatar(16.), cx));

        let in_ecosystem = self.active_project().is_some_and(|p| self.ecosystem_for(&p.id).is_some());

        // Every action is its own round chip.
        let danger = theme.danger;
        let notes_off =
            !self.active_project().and_then(|p| self.notes.read(cx).book(&p.id)).is_some_and(|b| b.notes_enabled);
        let chip_opt = |id: &'static str, icon: IconName, tip: Option<SharedString>, active: bool| {
            div()
                .id(id)
                .test_support()
                .flex_none()
                .size(px(FLOAT_HEIGHT))
                // In the middle of the bar, on the same line as the tabs.
                .mb(px(FLOAT_INSET))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                // Solid, like the tabs not on show; highlighted while a hover overlay is open.
                .map(|el| {
                    if active {
                        el.bg(shown).text_color(fg)
                    } else {
                        el.bg(tab).text_color(tab_fg).hover(|el| el.bg(shown).text_color(fg))
                    }
                })
                .when_some(tip, |el, tip| {
                    el.tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                })
                .child(Icon::new(icon).small())
        };
        let chip = |id: &'static str, icon: IconName, tip: SharedString| chip_opt(id, icon, Some(tip), false);

        let status_toggle = self.has_status(cx).then(|| {
            let hover_mode = layout.status_auto_hidden;
            let active = hover_mode && self.hover_overlay == Some(HoverOverlay::Status);
            let tip = (!hover_mode).then(|| {
                crate::keybindings::tooltip(
                    if layout.status_docked { "Hide the thread's status" } else { "Show the thread's status" },
                    "toggle_status",
                    cx,
                )
                .into()
            });
            chip_opt(
                "header-status",
                if layout.status_docked { IconName::PanelRightClose } else { IconName::PanelRightOpen },
                tip,
                active,
            )
            .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
            .on_hover(cx.listener(|this, hovered, window, cx| {
                this.on_trigger_hover(HoverOverlay::Status, *hovered, window, cx);
            }))
            .when(!hover_mode, |el| el.on_click(cx.listener(|this, _, window, cx| this.toggle_status(window, cx))))
        });
        let with_panes = |f: fn(&mut Panes, &mut Window, &mut Context<Panes>)| {
            cx.listener(move |this: &mut Self, _: &ClickEvent, window, cx| {
                if let Some(panes) = this.active_project().and_then(|p| this.panes.get(&p.id)).cloned() {
                    panes.update(cx, |p, cx| f(p, window, cx));
                }
            })
        };
        // Like a browser's tab-search button, at the far left: it hides or shows the sidebar, or
        // opens it as an overlay on hover when the window is too narrow to keep it docked.
        let sidebar_hover = layout.sidebar_auto_hidden;
        let sidebar_active = sidebar_hover && self.hover_overlay == Some(HoverOverlay::Sidebar);
        let sidebar_tip = (!sidebar_hover).then(|| {
            crate::keybindings::tooltip(
                if layout.sidebar_docked { "Hide the sidebar" } else { "Show the sidebar" },
                "toggle_sidebar",
                cx,
            )
            .into()
        });
        let sidebar_toggle = chip_opt(
            "header-sidebar",
            if layout.sidebar_docked { IconName::PanelLeftClose } else { IconName::PanelLeftOpen },
            sidebar_tip,
            sidebar_active,
        )
        .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
        .on_hover(cx.listener(|this, hovered, window, cx| {
            this.on_trigger_hover(HoverOverlay::Sidebar, *hovered, window, cx);
        }))
        .when(!sidebar_hover, |el| el.on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(window, cx))));
        // What can be opened as a tab sits beside the tabs, until its tab is there.
        let (github_open, notes_open) =
            panes.as_ref().map_or((true, true), |p| (p.read(cx).has_github(), p.read(cx).has_notes()));
        let github = (!github_open).then(|| {
            chip(
                "header-github",
                IconName::Github,
                crate::keybindings::tooltip("Pull requests and branches on GitHub", "open_github", cx).into(),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_github(window, cx)))
        });
        let notes = (!notes_open).then(|| {
            let tip = if notes_off { "Project notes are off" } else { "Project notes: what was put off for later" };
            chip("header-notes", IconName::StickyNote, crate::keybindings::tooltip(tip, "open_notes", cx).into())
                .relative()
                .when(notes_off, |el| {
                    el.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::CircleSlash).size(px(26.)).text_color(danger)),
                    )
                })
                .on_click(cx.listener(|this, _, window, cx| this.open_notes(window, cx)))
        });
        let new_terminal = has_panes.then(|| {
            chip(
                "header-new-terminal",
                IconName::Plus,
                crate::keybindings::tooltip("New terminal tab", "new_tab", cx).into(),
            )
            .on_click(with_panes(|p, window, cx| p.new_terminal(window, cx)))
        });

        h_flex()
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .items_end()
            // The same gap beside the floating things as above and below them, so the sidebar
            // button sits in the middle between the window's edge and the first tab.
            .gap(px(FLOAT_INSET))
            .px(px(FLOAT_INSET))
            .child(sidebar_toggle)
            .map(|el| match tabs {
                Some(tabs) => el.child(tabs).children(github).children(notes).children(new_terminal),
                None => el
                    .child(
                        h_flex()
                            .h(px(FLOAT_HEIGHT))
                            .mb(px(FLOAT_INSET))
                            .min_w_0()
                            .gap_2()
                            .children(avatar(20.))
                            .when_some(project_name, |el, name| {
                                el.child(div().flex_none().text_sm().text_color(muted).child(name))
                                    .child(div().flex_none().text_sm().text_color(muted).child("/"))
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .max_w(px(420.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_sm()
                                    .text_color(fg)
                                    .child(title),
                            ),
                    )
                    .children(github)
                    .children(notes)
                    .children(new_terminal),
            })
            .child(drag_area())
            .child(
                h_flex()
                    .h(px(FLOAT_HEIGHT))
                    .mb(px(FLOAT_INSET))
                    .flex_none()
                    .text_sm()
                    .text_color(waiting)
                    .child(status),
            )
            .when(has_panes, |el| {
                el.when(in_ecosystem, |el| {
                    el.child(
                        chip(
                            "header-ecosystem",
                            IconName::Workflow,
                            crate::keybindings::tooltip(
                                "The project's ecosystem: change sets across its repositories",
                                "open_ecosystem",
                                cx,
                            )
                            .into(),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.open_ecosystem_here(window, cx))),
                    )
                })
                .child(
                    chip(
                        "header-split-right",
                        IconName::Columns2,
                        crate::keybindings::tooltip("Split right", "split_right", cx).into(),
                    )
                    .on_click(with_panes(|p, window, cx| p.split(SplitDirection::Right, window, cx))),
                )
                .child(
                    chip(
                        "header-split-down",
                        IconName::Rows2,
                        crate::keybindings::tooltip("Split down", "split_down", cx).into(),
                    )
                    .on_click(with_panes(|p, window, cx| p.split(SplitDirection::Down, window, cx))),
                )
            })
            .children(status_toggle)
            .child(chip("close-window", IconName::X, "Close".into()).on_click(cx.listener(|this, _, window, cx| {
                this.save_layouts(cx);
                window.remove_window();
            })))
    }
}

/// The picture items of a project's right-click menu.
#[derive(Clone)]
struct ImageChoices {
    workspace: Entity<Workspace>,
    project_id: String,
    /// It shows a picture now (not its initials).
    showing: bool,
    /// The user chose its picture (or chose initials).
    chosen: bool,
    /// An icon was found in the project.
    found: bool,
}

impl ImageChoices {
    fn add_to(&self, menu: PopupMenu) -> PopupMenu {
        let item = |label: &'static str, image: Option<Option<store::ProjectImage>>| {
            let (workspace, id) = (self.workspace.clone(), self.project_id.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                workspace.update(cx, |w, cx| match image.clone() {
                    None => w.choose_project_image(&id, window, cx),
                    Some(image) => {
                        w.set_project_image(&id, image);
                        cx.notify();
                    }
                })
            })
        };
        menu.item(item("Choose image…", None))
            .when(self.chosen && self.found, |menu| menu.item(item("Use the project's icon", Some(None))))
            .when(self.showing, |menu| menu.item(item("Use initials", Some(Some(store::ProjectImage::Initials)))))
    }
}

/// An empty stretch of header that moves the window when dragged and maximizes it on double-click.
fn drag_area() -> impl IntoElement {
    div().id("drag").flex_1().h_full().on_mouse_down(MouseButton::Left, |event, window, _| {
        if event.click_count == 2 {
            window.zoom_window();
        } else {
            window.start_window_move();
        }
    })
}

/// `/home/me/Projects/TJ` -> `~/Projects/TJ`.
pub(crate) fn display_path(path: &std::path::Path, home: &std::path::Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Checkout {
    path: PathBuf,
    branch: Option<String>,
    status: CheckoutStatus,
}

impl Checkout {
    fn read(path: &Path) -> Option<Self> {
        Some(Self {
            path: path.to_owned(),
            branch: Some(git_branch(path)?),
            status: crate::changes::checkout_status(path),
        })
    }

    fn indicator(&self, selected: bool) -> CheckoutStatus {
        if selected { CheckoutStatus::Clean } else { self.status }
    }

    fn sidebar_entry(&self, project: &Path) -> (IconName, String) {
        match &self.branch {
            None => (IconName::Folder, "Local folder".into()),
            Some(branch) if self.path == project => (IconName::GitBranch, branch.clone()),
            Some(branch) => {
                let folder = self.path.file_name().unwrap_or_default().to_string_lossy();
                (IconName::GitFork, format!("{branch} · {folder}"))
            }
        }
    }
}

/// Resolve `(git_dir, common_dir)` for a repository checkout or linked worktree.
fn resolve_git_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git.clone(), dot_git));
    }
    if !dot_git.is_file() {
        return None;
    }
    let pointer = std::fs::read_to_string(&dot_git).ok()?;
    let rel = pointer.trim().strip_prefix("gitdir:")?.trim();
    let git_dir = {
        let p = Path::new(rel);
        if p.is_absolute() { p.to_path_buf() } else { root.join(p) }
    };
    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|s| {
            let p = Path::new(s.trim());
            if p.is_absolute() { p.to_path_buf() } else { git_dir.join(p) }
        })
        .unwrap_or_else(|| git_dir.clone());
    Some((git_dir, common_dir))
}

/// Non-recursive `.git` metadata directories worth watching for a project checkout.
fn git_watch_dirs(root: &Path) -> Vec<PathBuf> {
    let Some((git_dir, common_dir)) = resolve_git_dirs(root) else { return Vec::new() };
    let mut dirs = Vec::new();
    for candidate in [
        git_dir,
        common_dir.clone(),
        common_dir.join("refs/heads"),
        common_dir.join("refs/remotes"),
        common_dir.join("worktrees"),
    ] {
        if candidate.is_dir() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

/// Shared non-recursive OS watcher for `.git/` metadata across all open projects.
struct GitWatch {
    watcher: notify::RecommendedWatcher,
    dirs: std::sync::Arc<std::sync::Mutex<HashMap<PathBuf, HashSet<String>>>>,
    watched: HashSet<PathBuf>,
    _task: Option<Task<()>>,
}

impl GitWatch {
    fn new() -> notify::Result<(Self, smol::channel::Receiver<String>)> {
        use notify::EventKind;
        let (tx, rx) = smol::channel::bounded(64);
        let dirs: std::sync::Arc<std::sync::Mutex<HashMap<PathBuf, HashSet<String>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let dirs_cb = dirs.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            let Ok(map) = dirs_cb.lock() else { return };
            for path in &event.paths {
                for key in [Some(path.as_path()), path.parent()].into_iter().flatten() {
                    if let Some(ids) = map.get(key) {
                        for id in ids {
                            let _ = tx.try_send(id.clone());
                        }
                    }
                }
            }
        })?;
        Ok((Self { watcher, dirs, watched: HashSet::new(), _task: None }, rx))
    }

    fn sync(&mut self, desired: HashMap<PathBuf, HashSet<String>>) {
        use notify::{RecursiveMode, Watcher as _};
        let to_remove: Vec<PathBuf> = self.watched.iter().filter(|d| !desired.contains_key(*d)).cloned().collect();
        for dir in to_remove {
            let _ = self.watcher.unwatch(&dir);
            self.watched.remove(&dir);
        }
        for dir in desired.keys() {
            if !self.watched.contains(dir) && self.watcher.watch(dir, RecursiveMode::NonRecursive).is_ok() {
                self.watched.insert(dir.clone());
            }
        }
        if let Ok(mut map) = self.dirs.lock() {
            *map = desired;
        }
    }
}

/// Cached `git worktree list` paths keyed by common git dir and `<common>/worktrees` mtime so
/// steady-state status checks don't fork `git worktree list` every time.
fn worktree_paths(root: &Path, common_dir: &Path) -> Option<Vec<PathBuf>> {
    /// Common git dir -> (`worktrees` mtime, worktree paths).
    type WorktreeCache = HashMap<PathBuf, (Option<std::time::SystemTime>, Vec<PathBuf>)>;
    static CACHE: std::sync::LazyLock<std::sync::Mutex<WorktreeCache>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    let stamp = std::fs::metadata(common_dir.join("worktrees")).and_then(|m| m.modified()).ok();
    if let Ok(guard) = CACHE.lock()
        && let Some((cached_stamp, cached_paths)) = guard.get(common_dir)
        && *cached_stamp == stamp
        && cached_paths.iter().all(|p| p.exists())
    {
        return Some(cached_paths.clone());
    }
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(root).args(["worktree", "list", "--porcelain", "-z"]);
    crate::spawn_trace::record_cmd("workspace::worktree_list", &cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    let paths: Vec<PathBuf> = out
        .stdout
        .split(|b| *b == 0)
        .filter_map(|field| Some(PathBuf::from(std::ffi::OsStr::from_bytes(field.strip_prefix(b"worktree ")?))))
        .collect();
    if let Ok(mut guard) = CACHE.lock() {
        guard.insert(common_dir.to_path_buf(), (stamp, paths.clone()));
    }
    Some(paths)
}

/// Include linked worktrees even before they have been opened in TJ.
fn git_checkouts(root: &Path) -> Vec<Checkout> {
    if let Some((git_dir, common_dir)) = resolve_git_dirs(root)
        && (git_dir != common_dir || common_dir.join("worktrees").is_dir())
        && let Some(paths) = worktree_paths(root, &common_dir)
    {
        let trees: Vec<_> = paths.iter().filter_map(|path| Checkout::read(path)).collect();
        if trees.iter().any(|tree| tree.path == root) {
            return trees;
        }
    }
    Checkout::read(root).into_iter().collect()
}

/// The checked-out branch, read from `.git/HEAD` (a worktree's `.git` file points at its own
/// HEAD). A detached HEAD shows its short commit; outside git, `None`.
fn git_branch(project: &std::path::Path) -> Option<String> {
    let dot_git = project.join(".git");
    let head_file = if dot_git.is_file() {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let dir = pointer.trim().strip_prefix("gitdir:")?.trim();
        let dir = std::path::Path::new(dir);
        let dir = if dir.is_absolute() { dir.to_path_buf() } else { project.join(dir) };
        dir.join("HEAD")
    } else {
        dot_git.join("HEAD")
    };
    let head = std::fs::read_to_string(head_file).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref: refs/heads/") {
        Some(branch) => Some(branch.to_string()),
        None => (head.len() >= 7).then(|| head[..7].to_string()),
    }
}

/// "SeaBreeze" -> "SB", "my project" -> "MP", "tj" -> "TJ".
fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let letters: String = match words.as_slice() {
        [one] => {
            // Within one word, take its first letter and its next capital ("SeaBreeze" -> "SB").
            let mut chars = one.chars();
            let first = chars.next().into_iter();
            let capital = chars.find(|c| c.is_uppercase());
            first.chain(capital.or_else(|| one.chars().nth(1))).collect()
        }
        many => many.iter().take(2).filter_map(|w| w.chars().next()).collect(),
    };
    letters.to_uppercase()
}

pub(crate) fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// TJ asks for client-side decorations, and gpui-kit sets a 20 px shadow inset for them. When
/// the compositor draws the frame instead (Hyprland does), that inset is never cleared, and gpui
/// still counts it when keeping overlays inside the window: a full-window dialog backdrop gets
/// pushed 20 px down, leaving a strip at the top undimmed. A server-decorated window has no
/// shadow, so its inset is zero (the platform already sizes the window that way).
fn clear_stale_client_inset(window: &mut Window) {
    if matches!(window.window_decorations(), Decorations::Server) && window.client_inset().is_some_and(|i| i > px(0.)) {
        window.set_client_inset(px(0.));
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        clear_stale_client_inset(window);
        let transparent =
            cx.try_global::<Settings>().is_some_and(|s| s.draws_transparent(crate::power_profile::power_saver(cx)));
        if transparent != self.window_transparent {
            self.window_transparent = transparent;
            window.set_background_appearance(if transparent {
                WindowBackgroundAppearance::Transparent
            } else {
                WindowBackgroundAppearance::Opaque
            });
        }
        crate::caret::begin_frame(cx);
        let panes = self.active_project().and_then(|p| self.panes.get(&p.id)).cloned();
        let theme = cx.theme();
        let (bg, fg, danger) = (theme.background, theme.foreground, theme.danger);
        // Around the content is the window's frame, like a browser's: the sidebar's colour,
        // see-through with it. The top bar is part of it, with the tabs floating on it, and the
        // content below is the theme's own background.
        let alpha = crate::settings::sidebar_alpha(cx);
        let frame = theme.sidebar.opacity(alpha);
        let card_alpha = crate::settings::card_alpha(cx);
        let card = theme.sidebar_accent.opacity(card_alpha);
        let overlay_card = theme.sidebar_accent.opacity(0.5);

        let layout = self.chrome_layout(window, cx);
        // Clear any stale hover overlay once its sidebar docks back in or disappears.
        if let Some(side) = self.hover_overlay {
            let still_auto_hidden = match side {
                HoverOverlay::Sidebar => layout.sidebar_auto_hidden,
                HoverOverlay::Status => layout.status_auto_hidden,
            };
            if !still_auto_hidden {
                self.hover_overlay = None;
                self.hover_close_task = None;
                if self.hovered_panel == Some(side) {
                    self.hovered_panel = None;
                }
            }
        }

        // The thread's status sits in the frame at the right, under the top bar, mirroring the
        // sidebar on the left, for whichever pane is focused.
        let status = self
            .active_agent()
            .filter(|_| layout.status_docked)
            .and_then(|agent| agent.update(cx, |a, cx| a.status_column(card, cx)));

        // The window itself is transparent: only the content under the top bar paints an
        // opaque background, so the sidebar and the frame can be see-through.
        let sidebar = layout.sidebar_docked.then(|| self.sidebar(false, window, cx).into_any_element());
        let overlay = match self.hover_overlay {
            Some(HoverOverlay::Sidebar) if layout.sidebar_auto_hidden => Some(self.hover_overlay_layer(
                HoverOverlay::Sidebar,
                self.sidebar(true, window, cx).into_any_element(),
                cx,
            )),
            Some(HoverOverlay::Status) if layout.status_auto_hidden => self
                .active_agent()
                .and_then(|agent| agent.update(cx, |a, cx| a.status_column(overlay_card, cx)))
                .map(|el| self.hover_overlay_layer(HoverOverlay::Status, el, cx)),
            _ => None,
        };
        crate::caret::watch(h_flex())
            .relative()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleStatus, window, cx| this.toggle_status(window, cx)))
            .on_action(cx.listener(|this, _: &NextProject, window, cx| this.step_project(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousProject, window, cx| this.step_project(-1, window, cx)))
            .on_action(cx.listener(|this, _: &NextCheckout, window, cx| this.step_checkout(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousCheckout, window, cx| this.step_checkout(-1, window, cx)))
            .on_action(cx.listener(|this, _: &AddProject, window, cx| this.add_project_dialog(window, cx)))
            .on_action(cx.listener(|this, _: &NewThread, window, cx| this.new_thread_here(window, cx)))
            .on_action(cx.listener(|this, _: &NewWorktree, window, cx| this.new_worktree_here(window, cx)))
            .on_action(cx.listener(|this, _: &RemoveWorktree, window, cx| this.remove_worktree_here(window, cx)))
            .on_action(cx.listener(|this, _: &OpenSwitcher, window, cx| this.open_switcher(window, cx)))
            .on_action(cx.listener(|this, _: &SearchThreads, window, cx| this.open_search(window, cx)))
            .on_action(cx.listener(|this, _: &ProjectCommands, window, cx| {
                this.project_dialog(ProjectPage::Commands, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &RunProject, window, cx| this.project_job(crate::delivery::Job::Run, window, cx)),
            )
            .on_action(cx.listener(|this, _: &CheckProject, window, cx| {
                this.project_job(crate::delivery::Job::Checks, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &CommitChanges, window, cx| this.project_dialog(ProjectPage::Commit, window, cx)),
            )
            .on_action(cx.listener(|this, _: &CreatePullRequest, window, cx| {
                this.project_dialog(ProjectPage::PullRequest, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenGitHub, window, cx| this.open_github(window, cx)))
            .on_action(cx.listener(|this, _: &OpenUsage, window, cx| this.open_usage(window, cx)))
            .on_action(cx.listener(|this, _: &OpenEcosystem, window, cx| this.open_ecosystem_here(window, cx)))
            .on_action(cx.listener(|this, _: &OpenNotes, window, cx| this.open_notes(window, cx)))
            .on_action(cx.listener(|this, _: &OpenMarkdown, window, cx| {
                if let Some(thread) = this.active_thread() {
                    thread.update(cx, |t, cx| t.open_latest_markdown(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &OpenActivity, window, cx| {
                if let Some(thread) = this.active_thread() {
                    thread.update(cx, |t, cx| t.open_latest_activity(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &FocusAgent, window, cx| this.focus_agent(window, cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)))
            .size_full()
            .text_color(fg)
            .children(sidebar)
            .child(
                v_flex().flex_1().min_w_0().h_full().bg(frame).child(self.content_header(layout, cx)).child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .child(
                            v_flex()
                                .flex_1()
                                .h_full()
                                .min_w_0()
                                // Rounded at the top like a browser's page, so it sits in the
                                // frame. The views in it round their own backgrounds to match.
                                .rounded_t(px(crate::panes::CONTENT_RADIUS))
                                .overflow_hidden()
                                .bg(bg)
                                .when_some(crate::accounts::cached_block_reason(cx, AgentKind::Claude), |el, reason| {
                                    el.child(
                                        h_flex()
                                            .id("workspace-account-blocked-banner")
                                            .test_support()
                                            .gap_2()
                                            .px_4()
                                            .py_2()
                                            .items_center()
                                            .bg(danger.opacity(0.12))
                                            .border_b_1()
                                            .border_color(danger.opacity(0.35))
                                            .child(div().flex_1().min_w_0().text_xs().text_color(danger).child(reason))
                                            .child(
                                                Button::new("workspace-recheck-accounts")
                                                    .xsmall()
                                                    .ghost()
                                                    .label("Recheck")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.recheck_accounts(cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("workspace-open-accounts")
                                                    .xsmall()
                                                    .outline()
                                                    .label("Open Accounts")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_settings_tab(
                                                            crate::settings_view::SettingsTab::Accounts,
                                                            window,
                                                            cx,
                                                        );
                                                    })),
                                            ),
                                    )
                                })
                                .when_some(self.problem.clone(), |el, problem| {
                                    el.child(div().px_4().py_2().text_sm().text_color(danger).child(problem))
                                })
                                .child(div().flex_1().min_h_0().min_w_0().children(panes)),
                        )
                        .children(status),
                ),
            )
            .children(overlay)
    }
}

/// Which idle Claude processes to stop, given each thread's id, how long its process has been
/// idle, and whether it's the thread on screen: any idle for [`IDLE_STOP`], then the longest
/// idle past the [`IDLE_KEEP`] used last. The thread on screen is only stopped by time.
fn processes_to_stop(mut idle: Vec<(String, Duration, bool)>) -> Vec<String> {
    idle.sort_by_key(|(_, for_, _)| *for_);
    let mut kept = 0;
    let mut stop = Vec::new();
    for (id, for_, shown) in idle {
        if for_ < IDLE_STOP && (shown || kept < IDLE_KEEP) {
            kept += 1;
        } else {
            stop.push(id);
        }
    }
    stop
}

/// Each account's Claude config directory, for background jobs that name an account.
fn account_dirs(accounts: &Accounts, home: &std::path::Path, enabled: bool) -> crate::helper::AccountDirs {
    crate::helper::AccountDirs {
        enabled,
        default: accounts.get(&accounts.default).and_then(|a| a.config_path(home)),
        dirs: accounts.accounts.iter().map(|a| (a.id.clone(), a.config_path(home))).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DIRTY_CHECK, DIRTY_CHECK_POWER_SAVER, DIRTY_NUDGE_COOLDOWN, GitWatch, Launch, Workspace, dirty_nudge_wait,
        dirty_wait, git_watch_dirs,
    };
    use crate::store::{Paths, State, new_id};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Entity, SharedString, TestAppContext, VisualTestContext, WindowBounds, WindowOptions, bounds,
        point, px, size,
    };

    type Opened = (gpui_kit::AnyWindowHandle, Entity<Workspace>, Paths, std::path::PathBuf);

    fn open(cx: &mut TestAppContext) -> Opened {
        open_with_shell(cx, alacritty_terminal::tty::Shell::new("/bin/sh".into(), vec![]))
    }

    /// Terminals that print nothing (`sleep`), for tests that open one and let the scheduler
    /// run: a shell's prompt would wake the view from the PTY's thread, which the test
    /// scheduler rejects.
    pub(super) fn open_quiet(cx: &mut TestAppContext) -> Opened {
        open_with_shell(cx, alacritty_terminal::tty::Shell::new("sleep".into(), vec!["60".into()]))
    }

    fn open_with_shell(cx: &mut TestAppContext, shell: alacritty_terminal::tty::Shell) -> Opened {
        open_in(cx, &std::env::temp_dir().join(format!("tj-ws-{}", new_id())), shell)
    }

    /// Open on `root`, whose `home/` may already hold saved state.
    fn open_in(cx: &mut TestAppContext, root: &std::path::Path, shell: alacritty_terminal::tty::Shell) -> Opened {
        let project = root.join("demo-project");
        std::fs::create_dir_all(&project).unwrap();
        let paths = Paths::in_dir(&root.join("home"));
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::keymap::init(cx);
        });
        let user_home = root.join("user-home");
        std::fs::create_dir_all(&user_home).unwrap();
        let launch = Launch {
            project: Some(project.clone()),
            paths: Some(paths.clone()),
            home: Some(user_home),
            shell: Some(shell),
            no_summaries: true,
            ..Default::default()
        };
        let (window, workspace) = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds(point(px(0.), px(0.)), size(px(1400.), px(900.))))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Workspace::new(launch, window, cx))).unwrap()
        });
        (window, workspace, paths, project)
    }

    #[test]
    fn a_quiet_or_slow_project_is_checked_for_changes_less_often() {
        use std::time::Duration;
        let (ms, min) = (Duration::from_millis, |m: u64| Duration::from_secs(m * 60));
        // A lively project with a quick `git status` uses the 60s fallback (inotify handles `.git/`).
        assert_eq!(dirty_wait(true, false, ms(20)), DIRTY_CHECK);
        // Power-saver doubles the lively fallback interval.
        assert_eq!(dirty_wait(true, true, ms(20)), DIRTY_CHECK_POWER_SAVER);
        // A slow check backs off beyond the fallback floor.
        assert_eq!(dirty_wait(true, false, Duration::from_secs(10)), Duration::from_secs(100));
        // Never longer than a quiet project waits.
        assert_eq!(dirty_wait(true, false, min(5)), min(10));
        // No agent working and not on screen: ten minutes, quick or not.
        assert_eq!(dirty_wait(false, false, ms(20)), min(10));
        assert_eq!(dirty_wait(false, true, Duration::from_secs(4)), min(10));
        // Nudges coalesce bursts with a short cooldown and still respect slow-repo backoff.
        assert_eq!(dirty_nudge_wait(ms(20)), DIRTY_NUDGE_COOLDOWN);
        assert_eq!(dirty_nudge_wait(Duration::from_secs(1)), Duration::from_secs(10));
    }

    #[test]
    fn git_watch_notifies_project_when_head_changes() {
        use std::collections::{HashMap, HashSet};
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert!(std::process::Command::new("git").arg("-C").arg(dir).args(["init", "-q"]).status().unwrap().success());
        let (mut watch, rx) = GitWatch::new().expect("inotify watcher");
        let mut desired = HashMap::new();
        for watch_dir in git_watch_dirs(dir) {
            desired.entry(watch_dir).or_insert_with(HashSet::new).insert("proj-1".to_string());
        }
        assert!(!desired.is_empty(), "expected .git watch dirs for initialized repo");
        watch.sync(desired);
        // Touch `.git/HEAD` like a branch switch.
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/feature\n").unwrap();
        let notified = smol::block_on(async {
            smol::future::race(async { rx.recv().await.ok() }, async {
                smol::Timer::after(Duration::from_secs(2)).await;
                None
            })
            .await
        });
        assert_eq!(notified.as_deref(), Some("proj-1"));
    }

    #[gpui_kit::test]
    fn sidebar_creates_and_switches_threads_and_saves_them(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, first) = workspace.read_with(cx, |w, _| {
            let project = &w.state.projects[0];
            (project.id.clone(), w.active.clone().unwrap())
        });
        assert_eq!(workspace.read_with(cx, |w, _| w.state.projects[0].name.clone()), "demo-project");

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("new-thread-{project_id}")), cx);
        });
        let second = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        assert_ne!(second, first);
        assert_eq!(workspace.read_with(cx, |w, _| w.state.projects[0].threads.len()), 2);

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("thread-{first}")), cx);
        });
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first.clone()));

        let saved = State::load(&paths).unwrap();
        assert_eq!(saved.projects[0].threads.len(), 2);
        assert_eq!(saved.selected_thread, Some(first));
    }

    #[gpui_kit::test]
    fn agent_handoff_after_quota_failure_keeps_the_thread(cx: &mut TestAppContext) {
        use crate::agent::{AgentEvent, AgentKind, ScriptedAgent, ScriptedCall};
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        workspace.update_in(cx, |w, win, cx| w.switch_agent(&id, AgentKind::Codex, win, cx));
        let view = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        let (agent, _rx) = ScriptedAgent::start(vec![]);
        let old_calls = agent.log.clone();
        view.update_in(cx, |t, win, cx| {
            t.attach_scripted(agent);
            t.send("Repair the parser", cx);
            t.handle(AgentEvent::SessionInfo { session_id: "old".into(), model: Some("old-model".into()) }, cx);
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("Found a missing case".into()), cx);
            t.set_prompt("Unsent draft", win, cx);
        });
        workspace.update(cx, |w, cx| {
            w.scripted = Some(vec![]);
            w.continue_with(&id, AgentKind::Claude, cx);
            assert!(w.scripted.is_some(), "running turn cannot be transferred");
        });
        view.update(cx, |t, cx| {
            t.handle(
                AgentEvent::TurnFinished {
                    cost_usd: None,
                    process_total_usd: None,
                    duration_ms: None,
                    is_error: true,
                    error: Some("Quota exceeded".into()),
                },
                cx,
            );
            t.overview.goal = Some("Handle empty files".into());
            t.touched.insert("parser.rs".into());
        });
        let before = old_calls.lock().unwrap().len();
        workspace.update(cx, |w, cx| w.continue_with(&id, AgentKind::Claude, cx));
        assert_eq!(old_calls.lock().unwrap().len(), before);
        view.read_with(cx, |t, cx| {
            assert_eq!(t.agent_kind, AgentKind::Claude);
            assert_eq!(t.prompt_text(cx), "Unsent draft");
            assert!(t.session_id.is_none() && t.model.is_none());
            let calls = t.scripted_log.as_ref().unwrap().lock().unwrap();
            let [ScriptedCall::Prompt(prompt)] = calls.as_slice() else { panic!("{calls:?}") };
            assert!(prompt.contains(&paths.transcript(&id).display().to_string()));
            assert!(prompt.contains(&crate::composer::files_dir(&paths.transcript(&id)).display().to_string()));
            for part in ["Repair the parser", "Found a missing case", "Handle empty files", "parser.rs"] {
                assert!(prompt.contains(part), "{prompt}");
            }
            assert!(!prompt.contains("Unsent draft"));
        });
        let saved = State::load(&paths).unwrap();
        let meta = saved.thread(&id).unwrap().1;
        assert_eq!(meta.agent, AgentKind::Claude);
        assert!(meta.session_id.is_none());
        assert_eq!(meta.handoff_from, Some(AgentKind::Codex));
        workspace.update_in(cx, |w, win, cx| {
            w.threads.remove(&id);
            w.open_thread(&id, win, cx);
            let t = w.threads[&id].read(cx);
            assert!(t.has_pending_handoff(), "no target session was saved yet");
            assert!(t.model.is_none());
        });
        // A session ID can arrive before the adapter delivers the queued prompt.
        workspace.update_in(cx, |w, win, cx| {
            w.threads.remove(&id);
            let meta = w.state.thread_mut(&id).unwrap();
            meta.session_id = Some("early".into());
            meta.session_account = Some(view.read(cx).account_id.clone());
            w.open_thread(&id, win, cx);
            let t = w.threads[&id].read(cx);
            assert_eq!(t.session_id.as_deref(), Some("early"));
            assert!(t.has_pending_handoff());
        });
        workspace.update_in(cx, |w, win, cx| {
            w.threads.remove(&id);
            let meta = w.state.thread_mut(&id).unwrap();
            meta.handoff_from = None;
            meta.session_account = Some("different-account".into());
            w.open_thread(&id, win, cx);
            let t = w.threads[&id].read(cx);
            assert!(t.session_id.is_none() && t.has_pending_handoff());
        });
    }

    #[gpui_kit::test]
    fn agent_handoff_recovers_before_marker_and_chains_acp_targets(cx: &mut TestAppContext) {
        use crate::agent::{AgentEvent, AgentKind, PermissionMode, ScriptedAgent, ScriptedCall};
        let (window, workspace, paths, project) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        let first = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        let finish = || AgentEvent::TurnFinished {
            cost_usd: None,
            process_total_usd: None,
            duration_ms: None,
            is_error: false,
            error: None,
        };
        first.update(cx, |t, cx| {
            t.attach_scripted(ScriptedAgent::start(vec![]).0);
            t.send("Keep the parser compatible", cx);
            t.handle(finish(), cx);
            t.set_mode(PermissionMode::AcceptEdits, cx);
        });
        // Simulate a crash between the project save and the transcript append.
        workspace.update_in(cx, |w, win, cx| {
            let meta = w.state.thread_mut(&id).unwrap();
            meta.agent = AgentKind::Codex;
            meta.handoff_from = Some(AgentKind::Claude);
            w.save();
            w.threads.remove(&id);
            w.state = State::load(&paths).unwrap();
            w.open_thread(&id, win, cx);
            let t = w.threads[&id].read(cx);
            assert!(t.has_pending_handoff());
            assert_eq!(t.agent_kind, AgentKind::Codex);
        });
        let view = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        for to in [AgentKind::Antigravity, AgentKind::Codex] {
            workspace.update(cx, |w, cx| {
                w.scripted = Some(vec![]);
                w.continue_with(&id, to, cx);
                let (_, super::Backend::Acp(options)) = w.thread_config(&id, cx).unwrap() else { panic!() };
                assert_eq!(options.agent, to);
                assert_eq!(options.cwd, project);
                assert_eq!(options.permission_mode, PermissionMode::AcceptEdits);
                assert!(options.resume.is_none());
            });
            view.update(cx, |t, cx| {
                assert_eq!(t.agent_kind, to);
                assert!(matches!(t.scripted_log.as_ref().unwrap().lock().unwrap().as_slice(),
                    [ScriptedCall::Prompt(p)] if p.contains("Keep the parser compatible")));
                t.handle(AgentEvent::SessionInfo { session_id: to.label().into(), model: None }, cx);
                t.handle(finish(), cx);
                assert!(!t.has_pending_handoff());
            });
        }
        workspace.update_in(cx, |w, win, cx| {
            w.threads.remove(&id);
            w.state = State::load(&paths).unwrap();
            w.open_thread(&id, win, cx);
            let t = w.threads[&id].read(cx);
            assert_eq!(t.session_id.as_deref(), Some(AgentKind::Codex.label()));
            assert!(!t.has_pending_handoff());
        });
    }

    #[gpui_kit::test]
    fn codex_session_model_effort_and_mode_survive_reopening(cx: &mut TestAppContext) {
        use crate::agent::{AgentKind, PermissionMode};
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        workspace.update_in(cx, |w, window, cx| w.switch_agent(&id, AgentKind::Codex, window, cx));
        let thread = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        thread.update(cx, |t, cx| {
            t.session_id = Some("codex-test".into());
            t.set_model_choice(Some("gpt-a".into()), cx);
            t.set_effort(Some("high".into()), cx);
            t.set_mode(PermissionMode::AcceptEdits, cx);
        });
        workspace.update_in(cx, |w, window, cx| {
            w.threads.remove(&id);
            w.state = State::load(&paths).unwrap();
            w.open_thread(&id, window, cx);
        });
        let restored = workspace.read_with(cx, |w, _| w.threads[&id].clone());
        restored.read_with(cx, |t, _| {
            assert_eq!(t.agent_kind, AgentKind::Codex);
            assert_eq!(t.session_id.as_deref(), Some("codex-test"));
            assert_eq!(t.model_choice.as_deref(), Some("gpt-a"));
            assert_eq!(t.effort.as_deref(), Some("high"));
            assert_eq!(t.mode, PermissionMode::AcceptEdits);
        });
    }

    #[gpui_kit::test]
    fn a_new_thread_switches_agent_and_a_project_can_default_to_one(cx: &mut TestAppContext) {
        use crate::agent::{AgentEvent, AgentKind};
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, thread_id) =
            workspace.read_with(cx, |w, _| (w.state.projects[0].id.clone(), w.active.clone().unwrap()));
        let view = workspace.read_with(cx, |w, _| w.threads[&thread_id].clone());
        assert_eq!(view.read_with(cx, |t, _| t.agent_kind), AgentKind::Claude);
        view.update_in(cx, |t, window, cx| t.set_prompt("Half a thought", window, cx));

        // Before the first message: a new view for the new agent, keeping what was typed.
        workspace.update_in(cx, |w, window, cx| w.switch_agent(&thread_id, AgentKind::Antigravity, window, cx));
        let switched = workspace.read_with(cx, |w, _| w.threads[&thread_id].clone());
        assert_ne!(switched, view);
        assert_eq!(switched.read_with(cx, |t, _| t.agent_kind), AgentKind::Antigravity);
        assert_eq!(switched.read_with(cx, |t, cx| t.prompt_text(cx)), "Half a thought");
        let shown =
            workspace.read_with(cx, |w, cx| w.panes[&project_id].read(cx).agent_slot().read(cx).thread().cloned());
        assert_eq!(shown, Some(switched.clone()), "the pane shows the new view");
        let saved = State::load(&paths).unwrap();
        assert_eq!(saved.projects[0].threads[0].agent, AgentKind::Antigravity);
        // Its menus are Antigravity's: no Claude models or commands.
        let menus = switched.read_with(cx, |t, _| t.menus.clone());
        assert_eq!(menus.models, crate::agent::ModelChoice::unlisted(AgentKind::Antigravity));
        assert!(menus.commands.is_empty());

        // The fresh-thread switch cannot bypass the explicit handoff.
        switched.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("Hello".into()), cx);
        });
        workspace.update_in(cx, |w, window, cx| w.switch_agent(&thread_id, AgentKind::Claude, window, cx));
        let kept = workspace.read_with(cx, |w, _| w.threads[&thread_id].clone());
        assert_eq!(kept, switched);
        assert_eq!(kept.read_with(cx, |t, _| t.agent_kind), AgentKind::Antigravity);

        // The models a session lists are kept for the agent's next threads.
        let listed = vec![crate::agent::ModelChoice {
            value: "gemini-4-neon".into(),
            name: "Gemini 4 Neon".into(),
            description: String::new(),
            resolved: Some("Gemini 4 Neon".into()),
            efforts: vec!["low".into(), "high".into()],
        }];
        kept.update(cx, |t, cx| t.handle(AgentEvent::Models(listed.clone()), cx));
        assert_eq!(
            workspace.read_with(cx, |w, _| w.state.agent_models.get(&AgentKind::Antigravity).cloned()),
            Some(listed.clone())
        );

        // Made the project's default, new threads start with it and its listed models.
        workspace.update(cx, |w, cx| w.make_project_default_agent(cx));
        workspace.update_in(cx, |w, window, cx| w.new_thread(&project_id, window, cx));
        let next = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        assert_eq!(next.read_with(cx, |t, _| t.agent_kind), AgentKind::Antigravity);
        assert_eq!(next.read_with(cx, |t, _| t.menus.models.clone()), listed);
        assert_eq!(State::load(&paths).unwrap().projects[0].agent, Some(AgentKind::Antigravity));
    }

    /// Two threads in the demo project: (project id, first thread, second thread, which is active).
    fn two_threads(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> (String, String, String) {
        let (project_id, first) =
            workspace.read_with(cx, |w, _| (w.state.projects[0].id.clone(), w.active.clone().unwrap()));
        workspace.update_in(cx, |w, window, cx| w.new_thread(&project_id, window, cx));
        let second = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        (project_id, first, second)
    }

    #[gpui_kit::test]
    fn a_thread_that_asks_or_finishes_unseen_is_marked_until_looked_at_and_can_remind(cx: &mut TestAppContext) {
        use crate::attention::{AttentionKind, REMIND_10_MINUTES, REMIND_TOMORROW};
        use crate::thread::ThreadNeedsYou;
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (_, first, second) = two_threads(&workspace, cx);
        let ask = |thread: &str, kind: AttentionKind, cx: &mut VisualTestContext| {
            let view = workspace.read_with(cx, |w, _| w.threads[thread].clone());
            view.update(cx, |_, cx| cx.emit(ThreadNeedsYou { kind, detail: "Which colour?".into() }));
        };
        let unseen = |thread: &str, _: &mut VisualTestContext| {
            let saved = State::load(&paths).unwrap();
            saved.projects[0].threads.iter().find(|t| t.id == thread).unwrap().unseen.as_ref().map(|a| a.kind)
        };

        // The thread on screen, with the window focused, is being looked at: nothing to mark.
        workspace.update(cx, |w, _| w.window_active = true);
        ask(&second, AttentionKind::Finished, cx);
        assert_eq!(unseen(&second, cx), None);

        // One that isn't on screen is marked, and the mark is drawn in its row.
        ask(&first, AttentionKind::Question, cx);
        assert_eq!(unseen(&first, cx), Some(AttentionKind::Question));
        cx.update(|window, cx| window.render_frame(cx));
        // Selectors are 'static.
        let mark = |thread: &str| -> &'static str { format!("thread-unseen-{thread}").leak() };
        assert!(cx.debug_bounds(mark(&first)).is_some());
        assert!(cx.debug_bounds(mark(&second)).is_none());

        // With the window in the background, the thread on screen is marked too, until the
        // window is focused again.
        workspace.update(cx, |w, _| w.window_active = false);
        ask(&second, AttentionKind::Finished, cx);
        assert_eq!(unseen(&second, cx), Some(AttentionKind::Finished));
        workspace.update(cx, |w, cx| {
            w.window_active = true;
            w.mark_shown_seen(cx);
        });
        assert_eq!(unseen(&second, cx), None);

        // A button on the notification brings it back later; a reminder past due shows and goes.
        let respond = |action: Option<&str>, cx: &mut VisualTestContext| {
            let response = gpui_kit::SystemNotificationResponse {
                tag: first.clone().into(),
                action_id: action.map(|a| SharedString::from(a.to_string())),
            };
            workspace.update_in(cx, |w, window, cx| w.notification_response(response, window, cx));
        };
        let now = crate::store::now();
        respond(Some(REMIND_10_MINUTES), cx);
        let reminders = State::load(&paths).unwrap().reminders;
        assert_eq!(reminders.len(), 1);
        assert!(reminders[0].thread_id == first && (now + 600..=now + 602).contains(&reminders[0].due));
        respond(Some(REMIND_TOMORROW), cx);
        let reminders = State::load(&paths).unwrap().reminders;
        assert!(reminders.len() == 1 && reminders[0].due > now + 600, "the later one replaces it");
        workspace.update(cx, |w, cx| {
            w.state.reminders[0].due = now - 1;
            w.show_due_reminders(cx);
        });
        assert!(State::load(&paths).unwrap().reminders.is_empty());
        assert_eq!(unseen(&first, cx), Some(AttentionKind::Question), "still not looked at");

        // Clicking the notification opens the thread, which takes its mark and reminders off.
        respond(Some(REMIND_10_MINUTES), cx);
        respond(None, cx);
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first.clone()));
        assert_eq!(unseen(&first, cx), None);
        assert!(State::load(&paths).unwrap().reminders.is_empty());
    }

    #[gpui_kit::test]
    fn cursor_settings_are_offered_and_saved(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click("app-menu", cx);
            window.render_frame(cx);
        });
        cx.simulate_keystrokes("down enter");
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "Settings is the menu's first item");
        // The menu, closing, leaves the keyboard with the modal.
        let settle = |cx: &mut VisualTestContext| {
            cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
            cx.run_until_parked();
            cx.update(|window, cx| window.render_frame(cx));
        };
        settle(cx);
        cx.simulate_keystrokes("escape");
        settle(cx);
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog));
        cx.update(|window, cx| window.click("app-menu", cx));
        settle(cx);
        cx.simulate_keystrokes("down down enter");
        settle(cx);
        assert!(cx.update(|window, _| window.try_find("usage-history").is_some()), "then the usage history");
        cx.simulate_keystrokes("escape");
        settle(cx);
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog));
        workspace.update(cx, |w, cx| w.update_settings(cx, |s| s.cursor_glide_ms = 0));
        assert_eq!(crate::settings::Settings::load(&paths).cursor_glide_ms, 0);
        cx.update(|window, cx| window.render_frame(cx));
    }

    /// The carets tell a key's move from a click's by what the window root reports.
    #[gpui_kit::test]
    fn the_caret_clock_sees_frames_keys_and_clicks(cx: &mut TestAppContext) {
        use crate::caret::Clock;
        use gpui_kit::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent};
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| crate::caret::init(cx));
        let clock =
            |cx: &mut VisualTestContext| cx.update(|_, cx| cx.try_global::<Clock>().copied().unwrap_or_default());
        cx.update(|window, cx| window.render_frame(cx));
        let first = clock(cx).frame;
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(clock(cx).frame, first + 1, "each draw counts");

        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        workspace.update_in(cx, |w, window, cx| w.start_rename(&id, window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        for keys in ["a", "left"] {
            cx.update(|_, cx| cx.default_global::<Clock>().key = None);
            cx.simulate_keystrokes(keys);
            assert!(clock(cx).key.is_some(), "{keys} is seen");
        }

        let position = point(px(400.), px(300.));
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        assert!(clock(cx).pointer_down, "a press is seen");
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        assert!(!clock(cx).pointer_down && clock(cx).pointer.is_some(), "and its release");
    }

    #[gpui_kit::test]
    fn a_renamed_thread_keeps_its_name_until_cleared(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        workspace.update_in(cx, |w, window, cx| w.start_rename(&id, window, cx));
        cx.simulate_input("Release notes");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let saved = State::load(&paths).unwrap();
        let meta = &saved.projects[0].threads[0];
        assert_eq!((meta.title.as_deref(), meta.named), (Some("Release notes"), true));

        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let overview = crate::overview::Overview { title: Some("Changelog work".into()), ..Default::default() };
        thread.update(cx, |t, cx| t.apply_overview(overview, 0, cx));
        assert_eq!(thread.read_with(cx, |t, _| t.title.clone()).as_deref(), Some("Release notes"));

        // Escape keeps the old name; an empty name hands naming back to the overview.
        workspace.update_in(cx, |w, window, cx| w.start_rename(&id, window, cx));
        cx.simulate_input("Typo");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("escape");
        assert_eq!(thread.read_with(cx, |t, _| t.title.clone()).as_deref(), Some("Release notes"));
        assert!(workspace.read_with(cx, |w, _| w.renaming.is_none()));
        workspace.update(cx, |w, cx| w.rename_thread(&id, "  ", cx));
        cx.run_until_parked();
        let meta = State::load(&paths).unwrap().projects[0].threads[0].clone();
        assert_eq!((meta.title.as_deref(), meta.named), (Some("Changelog work"), false));
    }

    #[gpui_kit::test]
    fn a_project_can_be_renamed_and_cleared_back_to_its_folder_name(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, folder_name, project_path) = workspace.read_with(cx, |w, _| {
            let p = &w.state.projects[0];
            (p.id.clone(), p.name.clone(), p.path.clone())
        });
        assert_eq!(folder_name, "demo-project");

        // Give the project a notes file so we can verify its stored project name updates too.
        let notes = workspace.read_with(cx, |w, _| w.notes.clone());
        notes.update(cx, |n, cx| {
            n.edit(
                &project_id,
                &folder_name,
                &project_path,
                |book| {
                    book.add(crate::notes::NewNote { title: "Keep track".into(), ..Default::default() });
                },
                cx,
            );
        });

        workspace.update_in(cx, |w, window, cx| w.start_rename_project(&project_id, window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("Core App");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert!(workspace.read_with(cx, |w, _| w.renaming.is_none()));
        assert_eq!(State::load(&paths).unwrap().projects[0].name, "Core App");
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        assert_eq!(thread.read_with(cx, |t, _| t.menus.project_name.clone()), "Core App");
        assert_eq!(
            notes.read_with(cx, |n, _| n.book(&project_id).map(|b| b.project_name.clone())).as_deref(),
            Some("Core App")
        );

        // Escape keeps the previous name and closes the inline editor.
        workspace.update_in(cx, |w, window, cx| w.start_rename_project(&project_id, window, cx));
        cx.simulate_input("Mistake");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("escape");
        assert!(workspace.read_with(cx, |w, _| w.renaming.is_none()));
        assert_eq!(State::load(&paths).unwrap().projects[0].name, "Core App");

        // Clearing the name resets it back to the folder's name.
        workspace.update(cx, |w, cx| w.rename_project(&project_id, "   ", cx));
        cx.run_until_parked();
        assert_eq!(State::load(&paths).unwrap().projects[0].name, "demo-project");
        assert_eq!(thread.read_with(cx, |t, _| t.menus.project_name.clone()), "demo-project");
        assert_eq!(
            notes.read_with(cx, |n, _| n.book(&project_id).map(|b| b.project_name.clone())).as_deref(),
            Some("demo-project")
        );
    }

    #[gpui_kit::test]
    fn right_clicking_a_project_in_the_sidebar_can_rename_it(cx: &mut TestAppContext) {
        use gpui_kit::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent};
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let project_id = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());

        let header = cx.update(|window, cx| {
            window.render_frame(cx);
            window.try_find(SharedString::from(format!("project-{project_id}"))).expect("project header").bounds()
        });
        let spot = header.center();
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Right,
            position: spot,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Right,
            position: spot,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();

        // Menu items: New thread, Notes, (separator), Rename.
        for _ in 0..3 {
            cx.simulate_keystrokes("down");
        }
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();

        assert!(
            workspace.read_with(cx, |w, _| {
                matches!(w.renaming.as_ref(), Some((super::RenameTarget::Project(id), _)) if *id == project_id)
            }),
            "choosing Rename from the project context menu starts inline renaming"
        );
        cx.simulate_input("Renamed From Menu");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        assert!(workspace.read_with(cx, |w, _| w.renaming.is_none()));
        assert_eq!(State::load(&paths).unwrap().projects[0].name, "Renamed From Menu");
    }

    #[gpui_kit::test]
    fn picking_threads_swaps_the_one_agent_tab_and_keeps_the_terminals(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (_, first, second) = two_threads(&workspace, cx);
        let panes = workspace.read_with(cx, |w, _| w.panes.values().next().cloned().unwrap());
        panes.update_in(cx, |p, window, cx| p.new_terminal(window, cx));
        assert_eq!(panes.read_with(cx, |p, _| p.shape()), vec![1, 1], "the agent's tab and a terminal's");

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("header-tab-0"), cx);
            window.render_frame(cx);
            window.click(SharedString::from(format!("thread-{first}")), cx);
        });
        assert_eq!(panes.read_with(cx, |p, _| p.shape()), vec![1, 1], "no tab per thread");
        assert_eq!(panes.read_with(cx, |p, cx| p.active_thread_id(cx)), Some(first.clone()));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first));

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("thread-{second}")), cx);
        });
        assert_eq!(panes.read_with(cx, |p, _| p.shape()), vec![1, 1]);
        assert_eq!(panes.read_with(cx, |p, cx| p.active_thread_id(cx)), Some(second));
        let layout = panes.read_with(cx, |p, cx| p.snapshot(cx)).unwrap();
        assert_eq!(
            layout.tabs[0],
            crate::store::SplitLayout::Pane { view: crate::store::TabState::Agent },
            "saved without a thread id"
        );
    }

    #[gpui_kit::test]
    fn the_status_column_sits_in_the_frame_and_folds_when_the_window_is_narrow(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        thread.update(cx, |t, cx| {
            t.handle(crate::agent::AgentEvent::TextDelta("Started.".into()), cx);
            let overview = crate::overview::Overview { goal: Some("Ship it".into()), ..Default::default() };
            t.apply_overview(overview, 0, cx);
        });
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..3 {
                cx.update(|window, cx| window.render_frame(cx));
                cx.run_until_parked();
            }
        };
        let found = |cx: &mut VisualTestContext, id: &'static str| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from(id)).is_some()
            })
        };
        settle(cx);
        assert!(found(cx, "sidebar"), "a wide window shows the sidebar");
        assert!(found(cx, "status"), "and shows the status column");

        // In a wide window, the top bar button and Ctrl+Shift+D toggle the status column by hand.
        cx.update(|window, cx| window.click(SharedString::from("header-status"), cx));
        settle(cx);
        assert!(!found(cx, "status"), "hidden by hand");
        assert_eq!(State::load(&paths).unwrap().status_choice, Some(false), "and that's saved");
        cx.update(|window, cx| window.click(SharedString::from("header-status"), cx));
        settle(cx);
        assert!(found(cx, "status"), "shown again by hand");
        assert_eq!(State::load(&paths).unwrap().status_choice, None, "returns to following width");
        cx.simulate_keystrokes("ctrl-shift-d");
        settle(cx);
        assert!(!found(cx, "status"), "Ctrl+Shift+D hides it");
        cx.simulate_keystrokes("ctrl-shift-d");
        settle(cx);
        assert!(found(cx, "status"), "and shows it again");

        // First breakpoint: the projects/threads sidebar hides first; the overview stays docked.
        cx.simulate_resize(size(px(1000.), px(900.)));
        settle(cx);
        assert!(!found(cx, "sidebar"), "projects sidebar hides first");
        assert!(found(cx, "status"), "overview stays shown at the first breakpoint");

        // Second breakpoint: when even the overview wouldn't leave enough room, it hides second.
        cx.simulate_resize(size(px(900.), px(900.)));
        settle(cx);
        assert!(!found(cx, "sidebar"), "projects sidebar stays hidden");
        assert!(!found(cx, "status"), "overview hides second");

        // Widening brings the overview back first, then the projects sidebar.
        cx.simulate_resize(size(px(1000.), px(900.)));
        settle(cx);
        assert!(!found(cx, "sidebar"));
        assert!(found(cx, "status"), "overview returns first");

        // It belongs to the window, not the agent tab: in a wide window a split leaves it shown.
        cx.simulate_resize(size(px(1400.), px(900.)));
        settle(cx);
        assert!(found(cx, "sidebar"), "both sidebars return when wide");
        cx.update(|window, cx| {
            window.click(SharedString::from("header-split-right"), cx);
            window.render_frame(cx);
        });
        settle(cx);
        assert!(found(cx, "status"), "still shown beside a split");
    }

    #[gpui_kit::test]
    fn width_hidden_sidebars_open_as_hover_overlays_and_hide_on_leave(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        thread.update(cx, |t, cx| {
            t.handle(crate::agent::AgentEvent::TextDelta("Started.".into()), cx);
            let overview = crate::overview::Overview { goal: Some("Ship it".into()), ..Default::default() };
            t.apply_overview(overview, 0, cx);
        });
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..3 {
                cx.update(|window, cx| window.render_frame(cx));
                cx.run_until_parked();
            }
        };
        let bounds_of = |cx: &mut VisualTestContext, id: &'static str| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from(id)).map(|el| el.bounds())
            })
        };
        let move_to = |cx: &mut VisualTestContext, at: gpui_kit::Point<gpui_kit::Pixels>| {
            cx.simulate_mouse_move(at, None, gpui_kit::Modifiers::none());
            settle(cx);
        };

        // At 1400 px, a manually collapsed sidebar stays a click button — hovering it does not
        // open an overlay.
        settle(cx);
        cx.update(|window, cx| window.click(SharedString::from("header-sidebar"), cx));
        settle(cx);
        let trigger = bounds_of(cx, "header-sidebar").expect("sidebar trigger");
        move_to(cx, trigger.center());
        assert!(bounds_of(cx, "sidebar-overlay").is_none(), "manual collapse is not a hover button");
        cx.update(|window, cx| window.click(SharedString::from("header-sidebar"), cx));
        settle(cx);
        move_to(cx, point(px(500.), px(400.)));

        // First breakpoint (1000 px): left sidebar hides due to width and its button becomes a
        // hover overlay trigger.
        cx.simulate_resize(size(px(1000.), px(900.)));
        settle(cx);
        assert!(bounds_of(cx, "sidebar").is_none());
        assert!(bounds_of(cx, "status").is_some(), "overview is still docked");

        let trigger = bounds_of(cx, "header-sidebar").expect("sidebar trigger");
        move_to(cx, trigger.center());
        let overlay = bounds_of(cx, "sidebar-overlay").expect("hovering opens the sidebar overlay");
        assert!(bounds_of(cx, "sidebar").is_some(), "the sidebar renders inside the overlay");

        // Clicking the hover button does not collapse the saved preference or hide the overlay.
        cx.update(|window, cx| window.click(SharedString::from("header-sidebar"), cx));
        settle(cx);
        assert!(!State::load(&paths).unwrap().sidebar_collapsed, "hover button click does not save collapsed");
        assert!(bounds_of(cx, "sidebar-overlay").is_some(), "overlay stays open while hovered");

        // Moving from the trigger button into the overlay keeps it open; leaving hides it.
        move_to(cx, overlay.center());
        assert!(bounds_of(cx, "sidebar-overlay").is_some(), "stays open while pointer is inside the sidebar");
        move_to(cx, point(px(500.), px(400.)));
        assert!(bounds_of(cx, "sidebar-overlay").is_none(), "hides again when the pointer leaves the sidebar");

        // Hovering the trigger and moving away along the header closes it after the brief grace.
        move_to(cx, trigger.center());
        assert!(bounds_of(cx, "sidebar-overlay").is_some());
        move_to(cx, point(px(500.), px(20.)));
        cx.executor().advance_clock(std::time::Duration::from_millis(150));
        settle(cx);
        assert!(bounds_of(cx, "sidebar-overlay").is_none(), "closes when pointer never enters the overlay");

        // Second breakpoint (900 px): overview also hides due to width and becomes a hover button.
        cx.simulate_resize(size(px(900.), px(900.)));
        settle(cx);
        assert!(bounds_of(cx, "status").is_none());
        let status_trigger = bounds_of(cx, "header-status").expect("status trigger");
        move_to(cx, status_trigger.center());
        let status_overlay = bounds_of(cx, "status-overlay").expect("hovering opens the status overlay");
        assert!(bounds_of(cx, "status").is_some(), "the overview renders inside the overlay");

        // Moving into the status overlay keeps it open; leaving hides it.
        move_to(cx, status_overlay.center());
        assert!(bounds_of(cx, "status-overlay").is_some(), "stays open while pointer is inside the overview");
        move_to(cx, point(px(300.), px(400.)));
        assert!(bounds_of(cx, "status-overlay").is_none(), "hides again when the pointer leaves the overview");

        // Widening the window while an overlay is open clears the overlay and docks the sidebars.
        let trigger = bounds_of(cx, "header-sidebar").expect("sidebar trigger");
        move_to(cx, trigger.center());
        assert!(bounds_of(cx, "sidebar-overlay").is_some());
        cx.simulate_resize(size(px(1400.), px(900.)));
        settle(cx);
        assert!(bounds_of(cx, "sidebar-overlay").is_none(), "overlay clears once docked");
        assert!(bounds_of(cx, "sidebar").is_some(), "sidebar docks back in");
        assert!(bounds_of(cx, "status").is_some(), "overview docks back in");
    }

    #[gpui_kit::test]
    fn archiving_hides_a_thread_until_unarchived(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, first, second) = two_threads(&workspace, cx);
        workspace.update_in(cx, |w, window, cx| w.set_archived(&second, true, window, cx));
        let saved = State::load(&paths).unwrap();
        assert!(saved.projects[0].threads.iter().any(|t| t.id == second && t.archived));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first), "its tab closed");

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("archived-{project_id}")), cx);
        });
        assert!(workspace.read_with(cx, |w, _| w.show_archived.contains(&project_id)));
        workspace.update_in(cx, |w, window, cx| w.set_archived(&second, false, window, cx));
        assert!(!State::load(&paths).unwrap().projects[0].threads.iter().any(|t| t.archived));
    }

    #[test]
    fn idle_processes_past_the_time_or_the_limit_are_stopped() {
        use super::processes_to_stop;
        use std::time::Duration;
        let min = |m: u64| Duration::from_secs(m * 60);
        let idle = |list: &[(&str, u64, bool)]| {
            let mut stop =
                processes_to_stop(list.iter().map(|(id, m, shown)| (id.to_string(), min(*m), *shown)).collect());
            stop.sort();
            stop
        };
        assert!(idle(&[("a", 1, false), ("b", 2, false), ("c", 3, false)]).is_empty());
        assert_eq!(idle(&[("a", 1, false), ("b", 12, false)]), vec!["b"], "idle too long");
        assert_eq!(
            idle(&[("a", 1, false), ("b", 2, false), ("c", 3, false), ("d", 4, false), ("e", 5, false)]),
            vec!["d", "e"],
            "past the three used last"
        );
        // The thread on screen is kept past the limit, but not past the time.
        assert_eq!(idle(&[("a", 1, false), ("b", 2, false), ("c", 3, false), ("d", 4, true)]), Vec::<String>::new());
        assert_eq!(idle(&[("a", 1, false), ("d", 11, true)]), vec!["d"]);
    }

    #[gpui_kit::test]
    fn older_threads_are_opened_from_the_history(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, oldest) =
            workspace.read_with(cx, |w, _| (w.state.projects[0].id.clone(), w.active.clone().unwrap()));
        for _ in 0..6 {
            workspace.update_in(cx, |w, window, cx| w.new_thread(&project_id, window, cx));
        }
        let history = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, _| w.history(&project_id, false).into_iter().map(|t| t.id).collect::<Vec<_>>())
        };
        // The current draft is excluded. Five previous sessions and one older session remain.
        assert_eq!(history(cx).len(), 1);
        assert!(history(cx).contains(&oldest));

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("history-{project_id}")), cx);
            window.render_frame(cx);
        });
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog));
        cx.update(|window, cx| {
            window.click(SharedString::from(format!("history-thread-{oldest}")), cx);
            window.render_frame(cx);
        });
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog), "opening one closes the history");
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(oldest.clone()));
        // The selected thread is excluded from its own list.
        assert!(!history(cx).contains(&oldest));
        assert_eq!(history(cx).len(), 1);
    }

    #[gpui_kit::test]
    fn resume_lists_every_other_session_and_opens_the_one_picked(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, oldest) =
            workspace.read_with(cx, |w, _| (w.state.projects[0].id.clone(), w.active.clone().unwrap()));
        workspace.update(cx, |w, _| w.state.thread_mut(&oldest).unwrap().title = Some("Resume target".into()));
        for _ in 0..3 {
            workspace.update_in(cx, |w, window, cx| w.new_thread(&project_id, window, cx));
        }
        let current = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        let all = workspace.read_with(cx, |w, _| w.history(&project_id, true));
        assert_eq!(all.len(), 3, "every session but the one on show, recent ones included");
        assert!(all.iter().all(|t| t.id != current));
        assert!(workspace.read_with(cx, |w, _| w.history(&project_id, false)).is_empty());

        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        cx.update(|window, cx| window.render_frame(cx));
        thread.update_in(cx, |t, window, cx| {
            t.set_prompt("/resume", window, cx);
            t.submit(window, cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "/resume opens the picker");
        assert!(thread.read_with(cx, |t, cx| t.prompt_text(cx).is_empty()), "and isn't sent");
        assert!(thread.read_with(cx, |t, _| t.is_fresh()), "nothing went to the agent");

        cx.simulate_input("target");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(oldest));
    }

    #[gpui_kit::test]
    fn deleting_a_thread_removes_its_files_and_moves_on(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (_, first, second) = two_threads(&workspace, cx);
        let transcript = paths.transcript(&second);
        std::fs::create_dir_all(crate::composer::files_dir(&transcript)).unwrap();
        std::fs::write(&transcript, "{}\n").unwrap();

        // The confirmation opens without trouble; the test then deletes directly.
        workspace.update_in(cx, |w, window, cx| w.confirm_delete_thread(&second, window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        workspace.update_in(cx, |w, window, cx| w.delete_thread(&second, window, cx));

        let saved = State::load(&paths).unwrap();
        assert_eq!(saved.projects[0].threads.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), vec![first.clone()]);
        assert!(!transcript.exists() && !crate::composer::files_dir(&transcript).exists());
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first));
        assert!(workspace.read_with(cx, |w, _| !w.threads.contains_key(&second)));
    }

    #[gpui_kit::test]
    fn removing_a_project_forgets_it_but_leaves_its_folder(cx: &mut TestAppContext) {
        let (window, workspace, paths, project) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, first, _) = two_threads(&workspace, cx);
        std::fs::create_dir_all(paths.transcript(&first).parent().unwrap()).unwrap();
        std::fs::write(paths.transcript(&first), "{}\n").unwrap();
        workspace.update_in(cx, |w, window, cx| w.confirm_remove_project(&project_id, window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        workspace.update_in(cx, |w, window, cx| w.remove_project(&project_id, window, cx));

        assert!(State::load(&paths).unwrap().projects.is_empty());
        assert!(!paths.transcript(&first).exists());
        assert!(project.exists(), "the project's own folder is untouched");
        assert_eq!(workspace.read_with(cx, |w, _| (w.active.clone(), w.panes.len(), w.threads.len())), (None, 0, 0));
        cx.update(|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn changes_from_another_machine_show_and_a_project_removed_there_closes(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, first, second) = two_threads(&workspace, cx);
        let file = paths.project_file(&project_id);

        // Another machine deletes one thread and starts another.
        let mut theirs: crate::store::Project = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        theirs.threads.retain(|t| t.id != second);
        theirs.deleted_threads.push(second.clone());
        let mut started = theirs.threads[0].clone();
        started.id = "from-another-machine".into();
        started.title = Some("Started elsewhere".into());
        started.updated_at = crate::store::now() + 60;
        theirs.threads.insert(0, started);
        std::fs::write(&file, serde_json::to_vec_pretty(&theirs).unwrap()).unwrap();
        workspace.update_in(cx, |w, window, cx| w.pick_up_project_files(window, cx));
        let ids: Vec<String> =
            workspace.read_with(cx, |w, _| w.state.projects[0].threads.iter().map(|t| t.id.clone()).collect());
        assert_eq!(ids, vec!["from-another-machine".to_string(), first]);
        assert!(workspace.read_with(cx, |w, _| !w.threads.contains_key(&second)), "its view is closed");
        assert_ne!(workspace.read_with(cx, |w, _| w.active.clone()), Some(second));
        cx.update(|window, cx| window.render_frame(cx));

        // The project is removed there: it closes here, and isn't written back.
        std::fs::remove_file(&file).unwrap();
        workspace.update_in(cx, |w, window, cx| w.pick_up_project_files(window, cx));
        assert_eq!(
            workspace.read_with(cx, |w, _| (w.state.projects.len(), w.active.clone(), w.panes.len())),
            (0, None, 0)
        );
        workspace.update(cx, |w, _| w.save());
        assert!(!file.exists());
        cx.update(|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn a_project_shows_its_icon_or_a_chosen_image_or_initials(cx: &mut TestAppContext) {
        use crate::store::ProjectImage;
        let (window, workspace, paths, project) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let project_id = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());
        let picture = |workspace: &Entity<Workspace>, cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, _| w.project_picture(&w.state.projects[0]))
        };
        assert_eq!(picture(&workspace, cx), None, "no icon in the folder: initials");

        // An icon in the project is found in the background.
        std::fs::create_dir_all(project.join("assets")).unwrap();
        image::RgbaImage::new(256, 256).save(project.join("assets/logo.png")).unwrap();
        workspace.update(cx, |w, cx| {
            w.found_icons.clear();
            w.find_icons(cx);
        });
        cx.run_until_parked();
        assert_eq!(picture(&workspace, cx), Some(project.join("assets/logo.png")));

        // A chosen image is copied into TJ's folder and saved.
        let chosen = project.join("mine.png");
        image::RgbaImage::new(64, 64).save(&chosen).unwrap();
        workspace.update(cx, |w, _| w.use_image_file(&project_id, &chosen)).unwrap();
        let copy = picture(&workspace, cx).unwrap();
        assert!(copy.starts_with(paths.project_images_dir()) && copy.is_file());
        assert_eq!(State::load(&paths).unwrap().projects[0].image, Some(ProjectImage::File { path: copy.clone() }));
        assert!(workspace.update(cx, |w, _| w.use_image_file(&project_id, &project.join("nope.txt"))).is_err());
        cx.update(|window, cx| window.render_frame(cx));

        // Initials replace it (and its copy goes); resetting goes back to the project's icon.
        workspace.update(cx, |w, _| w.set_project_image(&project_id, Some(ProjectImage::Initials)));
        assert_eq!(picture(&workspace, cx), None);
        assert!(!copy.exists());
        workspace.update(cx, |w, _| w.set_project_image(&project_id, None));
        assert_eq!(picture(&workspace, cx), Some(project.join("assets/logo.png")));
        cx.update(|window, cx| window.render_frame(cx));

        // Removing the project deletes its copied image.
        workspace.update(cx, |w, _| w.use_image_file(&project_id, &chosen)).unwrap();
        let copy = picture(&workspace, cx).unwrap();
        workspace.update_in(cx, |w, window, cx| w.remove_project(&project_id, window, cx));
        assert!(!copy.exists());
        assert!(chosen.exists(), "the original is never touched");
    }

    #[gpui_kit::test]
    fn the_github_button_opens_the_projects_github_tab_and_remembers_its_account(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("header-github"), cx);
        });
        let panes = workspace.read_with(cx, |w, _| w.panes.values().next().cloned().unwrap());
        assert!(panes.read_with(cx, |p, _| p.github_is_showing()), "the GitHub page opens as a tab");
        assert!(panes.read_with(cx, |p, cx| p.snapshot(cx)).is_some_and(|l| {
            l.tabs.contains(&crate::store::SplitLayout::Pane { view: crate::store::TabState::GitHub })
        }));
        // Opening it again shows the same tab instead of another.
        workspace.update_in(cx, |w, window, cx| w.open_github(window, cx));
        assert_eq!(panes.read_with(cx, |p, _| p.shape()), vec![1, 1]);

        // Its button goes while the tab is open; the others stay, left of the new tab button.
        let left = |id: &'static str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from(id)).map(|el| el.bounds().left())
            })
        };
        assert_eq!(left("header-github", cx), None);
        assert!(left("header-notes", cx).unwrap() < left("header-new-terminal", cx).unwrap());
        panes.update_in(cx, |p, window, cx| p.close_tab(window, cx));
        assert!(left("header-github", cx).unwrap() < left("header-notes", cx).unwrap());

        // An account picked in the tab is kept for the project.
        let github = workspace.read_with(cx, |w, _| w.githubs.values().next().cloned().unwrap());
        github.update(cx, |_, cx| cx.emit(crate::github_view::GitHubEvent::AccountChosen(Some("work-login".into()))));
        assert_eq!(State::load(&paths).unwrap().projects[0].github_account.as_deref(), Some("work-login"));
        github.update(cx, |_, cx| cx.emit(crate::github_view::GitHubEvent::AccountChosen(None)));
        assert_eq!(State::load(&paths).unwrap().projects[0].github_account, None);

        // So is the merge method picked last.
        use crate::github::MergeMethod;
        github.update(cx, |_, cx| cx.emit(crate::github_view::GitHubEvent::MergeMethodChosen(MergeMethod::Merge)));
        assert_eq!(State::load(&paths).unwrap().projects[0].github_merge_method, Some(MergeMethod::Merge));

        // And whether to pull the base branch after merging.
        github.update(cx, |_, cx| cx.emit(crate::github_view::GitHubEvent::PullAfterMergeChosen(true)));
        assert!(State::load(&paths).unwrap().projects[0].github_pull_after_merge);
    }

    #[gpui_kit::test]
    fn github_polling_runs_only_while_visible_in_an_active_window(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        workspace.update_in(cx, |w, window, cx| {
            w.window_active = true;
            w.open_github(window, cx);
        });
        let github = workspace.read_with(cx, |w, _| w.githubs.values().next().cloned().unwrap());
        github.update(cx, |g, cx| {
            g.pretend_ready(cx);
            g.set_visible(false, cx);
        });
        workspace.update(cx, |w, cx| w.sync_github_polling(cx));
        assert!(github.read_with(cx, |g, _| g.is_polling()), "polls while visible in an active window");

        workspace.update(cx, |w, cx| {
            w.window_active = false;
            w.sync_github_polling(cx);
        });
        assert!(!github.read_with(cx, |g, _| g.is_polling()), "stops when window is unfocused");

        workspace.update(cx, |w, cx| {
            w.window_active = true;
            w.sync_github_polling(cx);
        });
        assert!(github.read_with(cx, |g, _| g.is_polling()), "resumes when window regains focus");

        let thread_id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        workspace.update_in(cx, |w, window, cx| w.open_thread(&thread_id, window, cx));
        assert!(!github.read_with(cx, |g, _| g.is_polling()), "stops when another tab is active");
    }

    #[gpui_kit::test]
    fn other_repos_waits_under_the_github_menu_until_something_is_tracked(cx: &mut TestAppContext) {
        let (window, workspace, _paths, _project) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let project_id = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());
        cx.simulate_keystrokes("ctrl-shift-g");
        cx.run_until_parked();
        let github = workspace.read_with(cx, |w, _| w.githubs.get(&project_id).cloned().unwrap());
        let prs = workspace.read_with(cx, |w, _| w.prs_views.get(&project_id).cloned().unwrap());
        github.update(cx, |g, cx| g.pretend_ready(cx));
        cx.update(|window, cx| window.render_frame(cx));

        // Nothing tracked: no Other repos tab, just the ⋮ menu at the end of the page tabs.
        assert!(!github.read_with(cx, |g, cx| g.has_tracked_tab(cx)));
        assert!(cx.debug_bounds("github-page-actions").is_some(), "the page tabs are drawn");
        assert!(cx.debug_bounds("github-page-tracked").is_none());
        assert!(cx.debug_bounds("github-more").is_some());

        // Its "Add PR from another repo" opens the page with the link field ready.
        github.update_in(cx, |g, window, cx| g.add_other_repo_pr_for_test(window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert!(github.read_with(cx, |g, cx| g.is_showing_tracked(cx)));
        assert!(github.read_with(cx, |g, cx| g.has_tracked_tab(cx)), "the tab shows while it's open");
        assert!(prs.read_with(cx, |p, _| p.is_adding()));
        assert!(cx.debug_bounds("github-page-tracked").is_some());
        assert!(cx.debug_bounds("github-more").is_none());

        // Leaving it with nothing tracked puts it back under the menu.
        cx.simulate_keystrokes("escape");
        github.update(cx, |g, cx| g.show_pull_requests_for_test(cx));
        assert!(!github.read_with(cx, |g, cx| g.has_tracked_tab(cx)));

        // Once one is tracked, the tab stays.
        github.update_in(cx, |g, window, cx| g.add_other_repo_pr_for_test(window, cx));
        cx.simulate_input("https://gitlab.com/group/proj/-/merge_requests/4");
        cx.simulate_keystrokes("enter enter");
        github.update(cx, |g, cx| g.show_pull_requests_for_test(cx));
        assert_eq!(prs.read_with(cx, |p, cx| p.count(cx)), 1);
        assert!(github.read_with(cx, |g, cx| g.has_tracked_tab(cx)));
    }

    #[gpui_kit::test]
    fn ctrl_alt_a_in_the_github_tab_sends_a_failed_job_or_review_feedback_to_the_agent(cx: &mut TestAppContext) {
        use crate::github::{RunState, WorkflowRun};
        let (window, workspace, _paths, _project) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let project_id = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        cx.simulate_keystrokes("ctrl-shift-g");
        cx.run_until_parked();
        let github = workspace.read_with(cx, |w, _| w.githubs.get(&project_id).cloned().unwrap());
        github.update(cx, |g, cx| g.pretend_ready(cx));

        // A failed run on the Actions page: its failed job goes, with the log.
        let run = WorkflowRun {
            id: 7,
            number: 126,
            attempt: 1,
            workflow: "CI".into(),
            title: "Add a cache".into(),
            event: "push".into(),
            branch: "cache".into(),
            sha: "abcdef1".into(),
            actor: "me".into(),
            state: RunState::Failed,
            started_at: String::new(),
            updated_at: String::new(),
            url: String::new(),
        };
        let jobs = crate::github::parse_jobs(&serde_json::json!({ "jobs": [
            { "id": 1, "name": "fmt", "status": "completed", "conclusion": "success", "steps": [] },
            { "id": 2, "name": "test", "status": "completed", "conclusion": "failure", "steps": [
                { "name": "cargo test", "status": "completed", "conclusion": "failure" }
            ] }
        ] }));
        let log = vec!["$ cargo test".to_string(), "Error: 1 test failed".to_string()];
        github.update(cx, |g, cx| g.pretend_run(run, jobs, vec![(2, log)], cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("github-page-actions").is_some(), "the GitHub tab is drawn");
        assert!(cx.debug_bounds("github-job-fix-2").is_some(), "the failed job has Fix in thread");
        assert!(cx.debug_bounds("github-job-fix-1").is_none(), "a passed one doesn't");
        cx.update(|window, cx| window.focus(&gpui_kit::Focusable::focus_handle(github.read(cx), cx), cx));
        cx.simulate_keystrokes("ctrl-alt-a");
        let (labels, texts) = thread.read_with(cx, |t, _| t.quote_parts());
        assert_eq!(labels, ["CI · test failed"]);
        assert!(texts[0].contains("failed at step 1 \"cargo test\""), "{texts:?}");
        assert!(texts[0].contains("Error: 1 test failed"), "{texts:?}");
        let focused = cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "the caret is in the prompt box");

        // A pull request: the feedback from others goes as one chip.
        let detail = crate::github::parse_detail(
            &serde_json::json!({
                "number": 12, "title": "Add a cache", "headRefName": "cache", "author": { "login": "me" },
                "comments": [],
                "reviews": [{ "author": { "login": "ana" }, "state": "CHANGES_REQUESTED", "body": "A few things.", "submittedAt": "2026-11-01T00:00:00Z" }]
            }),
            &serde_json::json!([{ "id": 5, "path": "src/cache.rs", "line": 3, "side": "RIGHT", "user": { "login": "ana" }, "body": "Don't unwrap.", "diff_hunk": "@@ -1 +1,3 @@\n+unwrap()" }]),
            String::new(),
        );
        github.update(cx, |g, cx| g.pretend_pr(detail.clone(), cx));
        // The agent's tab came to the front; bring the GitHub tab back.
        cx.simulate_keystrokes("ctrl-shift-g");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("github-address-0").is_some(), "the review has Address in thread");
        cx.update(|window, cx| window.focus(&gpui_kit::Focusable::focus_handle(github.read(cx), cx), cx));
        cx.simulate_keystrokes("ctrl-alt-a");
        let (labels, texts) = thread.read_with(cx, |t, _| t.quote_parts());
        assert_eq!(labels[1], "Review · #12 · 2 comments");
        assert!(texts[1].contains("ana requested changes:\n> A few things."), "{texts:?}");
        assert!(texts[1].contains("`src/cache.rs` line 3:\n```diff\n@@ -1 +1,3 @@\n+unwrap()\n```"), "{texts:?}");

        // The line comment's thread is on the conversation too, still open; the branch is
        // up to date, so there's no Update branch.
        cx.simulate_keystrokes("ctrl-shift-g");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("github-thread-5").is_some(), "the thread shows on the conversation");
        assert!(cx.debug_bounds("github-unresolved").is_some(), "the tab counts it as unresolved");
        assert!(cx.debug_bounds("github-out-of-date").is_none());
        assert!(cx.debug_bounds("github-stacked").is_none());

        // Once resolved it folds away, isn't counted, and isn't sent again; a base that moved
        // on offers Update branch.
        let mut detail = detail;
        detail.review_threads = vec![crate::github::ReviewThread { id: "PRRT_1".into(), root: 5, resolved: true }];
        detail.behind_by = 2;
        detail.stacked = vec![13];
        github.update(cx, |g, cx| g.pretend_pr(detail, cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("github-thread-head-5").is_some(), "the resolved thread keeps its header");
        assert!(cx.debug_bounds("github-unresolved").is_none());
        assert!(cx.debug_bounds("github-out-of-date").is_some(), "Update branch is offered");
        assert!(cx.debug_bounds("github-stacked").is_some(), "a pull request built on this one is mentioned");
        cx.update(|window, cx| window.focus(&gpui_kit::Focusable::focus_handle(github.read(cx), cx), cx));
        cx.simulate_keystrokes("ctrl-alt-a");
        let (labels, texts) = thread.read_with(cx, |t, _| t.quote_parts());
        assert_eq!(labels[2], "Review · #12 · 1 comment");
        assert!(!texts[2].contains("Don't unwrap."), "{texts:?}");
    }

    #[gpui_kit::test]
    fn the_github_conversation_steps_from_comment_to_comment(cx: &mut TestAppContext) {
        let (window, workspace, _paths, _project) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let project_id = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());
        cx.simulate_keystrokes("ctrl-shift-g");
        cx.run_until_parked();
        let github = workspace.read_with(cx, |w, _| w.githubs.get(&project_id).cloned().unwrap());
        let comment = |day: u32, lines: usize| {
            serde_json::json!({
                "author": { "login": "ana" }, "body": "A line.\n\n".repeat(lines),
                "createdAt": format!("2026-11-{day:02}T00:00:00Z")
            })
        };
        let detail = crate::github::parse_detail(
            &serde_json::json!({
                "number": 12, "title": "Add a cache", "headRefName": "cache", "author": { "login": "me" },
                "body": "What it does.",
                "comments": [comment(1, 40), comment(2, 40), comment(3, 1)], "reviews": []
            }),
            &serde_json::json!([]),
            String::new(),
        );
        github.update(cx, |g, cx| {
            g.pretend_ready(cx);
            g.pretend_pr(detail, cx);
        });
        for _ in 0..2 {
            cx.update(|window, cx| window.render_frame(cx));
        }
        cx.update(|window, cx| window.focus(&gpui_kit::Focusable::focus_handle(github.read(cx), cx), cx));
        let press = |keys: &str, cx: &mut VisualTestContext| {
            cx.simulate_keystrokes(keys);
            cx.update(|window, cx| window.render_frame(cx));
            github.read_with(cx, |g, _| g.comment_place())
        };
        let view = cx.debug_bounds("github-conversation").unwrap();
        // The bar beside a picked comment starts 12px into its row.
        let at_top = |cx: &mut VisualTestContext| {
            let bar = cx.debug_bounds("github-comment-picked").expect("the picked comment is marked");
            (bar.top() - view.top() - px(12.)).abs() < px(1.)
        };

        let (pin, first, _) = press("alt-down", cx);
        assert_eq!(pin, Some(0));
        assert!(first > px(0.) && at_top(cx), "the first comment is at the top");
        let (pin, second, _) = press("alt-down", cx);
        assert_eq!(pin, Some(1));
        assert!(second > first && at_top(cx));
        // The last one is too short to reach the top, but it's still the one picked.
        let (pin, third, end) = press("alt-down", cx);
        assert_eq!((pin, third), (Some(2), end));
        assert_eq!(press("alt-down", cx).0, Some(2), "Next stops at the last comment");
        assert_eq!(press("alt-up", cx), (Some(1), second, end));

        // Scrolled by hand partway into it, Previous goes back to its start first.
        cx.simulate_event(gpui_kit::ScrollEvent {
            position: view.center(),
            delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-50.))),
            ..Default::default()
        });
        cx.update(|window, cx| window.render_frame(cx));
        let (pin, down, _) = github.read_with(cx, |g, _| g.comment_place());
        assert_eq!(pin, None, "scrolling lets go of the pick");
        assert!(down > second);
        assert_eq!(press("alt-up", cx), (Some(1), second, end));

        assert_eq!(press("alt-end", cx), (Some(2), end, end));
        assert_eq!(press("alt-home", cx), (None, px(0.), end));

        // The bar's buttons do the same.
        let next = cx.debug_bounds("github-comments-next").unwrap().center();
        cx.simulate_click(next, gpui_kit::Modifiers::none());
        assert_eq!(github.read_with(cx, |g, _| g.comment_place()), (Some(0), first, end));
        let bottom = cx.debug_bounds("github-comments-bottom").unwrap().center();
        cx.simulate_click(bottom, gpui_kit::Modifiers::none());
        assert_eq!(github.read_with(cx, |g, _| g.comment_place()), (Some(2), end, end));
    }

    #[gpui_kit::test]
    fn an_unreadable_state_file_is_kept_aside_at_launch(cx: &mut TestAppContext) {
        let root = std::env::temp_dir().join(format!("tj-ws-{}", new_id()));
        let paths = Paths::in_dir(&root.join("home"));
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::write(paths.state_file(), "{\"projects\": [oops").unwrap();

        let quiet = alacritty_terminal::tty::Shell::new("sleep".into(), vec!["60".into()]);
        let (window, workspace, paths, _) = open_in(cx, &root, quiet);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let problem = workspace.read_with(cx, |w, _| w.problem.clone()).unwrap();
        assert!(problem.contains("the old file is kept as"), "{problem}");
        let kept: Vec<_> = std::fs::read_dir(&paths.data_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("state.json.unreadable-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), "{\"projects\": [oops", "untouched");
        assert!(State::load(&paths).is_ok(), "the fresh state saved in its place reads back");
    }

    #[gpui_kit::test]
    fn a_folder_of_repos_shows_its_tracked_prs_on_the_github_tab(cx: &mut TestAppContext) {
        use crate::notes::Author;
        use crate::tracked::Forge;
        let (window, workspace, _paths, project) = open_quiet(cx);
        // No remote of its own, but a fork in a subfolder: a folder of repositories.
        std::fs::create_dir_all(project.join("upstream/fork/.git")).unwrap();
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let (project_id, first) =
            workspace.read_with(cx, |w, _| (w.state.projects[0].id.clone(), w.active.clone().unwrap()));
        let store = workspace.read_with(cx, |w, _| w.notes.clone());

        // Ctrl+Shift+G opens the GitHub tab, which finds no remote and shows Other repos alone.
        cx.simulate_keystrokes("ctrl-shift-g");
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        let github = workspace.read_with(cx, |w, _| w.githubs.get(&project_id).cloned().unwrap());
        assert!(github.read_with(cx, |g, cx| g.is_showing_tracked(cx)), "the Other repos page stands in");
        cx.update(|window, cx| window.render_frame(cx));

        // A mailed patch tracked from the keyboard: its link, Enter, a note, Enter.
        let prs = workspace.read_with(cx, |w, _| w.prs_views.get(&project_id).cloned().unwrap());
        cx.simulate_keystrokes("alt-n");
        assert!(prs.read_with(cx, |p, _| p.is_adding()));
        cx.simulate_input("https://lore.kernel.org/linux-bluetooth/abc@x.org/");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("Battery quirk");
        cx.simulate_keystrokes("enter");
        assert!(!prs.read_with(cx, |p, _| p.is_adding()));
        let book = store.read_with(cx, |s, _| s.book(&project_id).cloned().unwrap());
        let pr = &book.prs[0];
        assert_eq!((pr.forge, pr.note.as_str(), pr.added_by), (Forge::MailingList, "Battery quirk", Author::User));
        let lore = "https://lore.kernel.org/linux-bluetooth/abc@x.org";
        assert_eq!(prs.read_with(cx, |p, cx| p.selected_url(cx)).as_deref(), Some(lore));

        // `gh pr create` in a thread prints its link: the PR is tracked, from that thread.
        let thread = workspace.read_with(cx, |w, _| w.threads.get(&first).cloned().unwrap());
        let url = "https://github.com/o/r/pull/7".to_string();
        thread.update(cx, |_, cx| {
            cx.emit(crate::thread::ThreadOpenedPrs { urls: vec![url.clone(), url.clone()], folder: None })
        });
        let book = store.read_with(cx, |s, _| s.book(&project_id).cloned().unwrap());
        assert_eq!(book.prs.len(), 2, "the same link twice is one PR");
        let gh = book.tracked(&url).unwrap();
        assert_eq!((gh.forge, gh.added_by), (Forge::GitHub, Author::Agent));
        assert_eq!(gh.source.as_ref().and_then(|s| s.thread.as_deref()), Some(first.as_str()));
        assert_eq!(github.read_with(cx, |g, cx| g.title(cx)), "GitHub · 2", "the tab counts the open ones");

        // Delete stops tracking the picked one.
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("delete");
        assert_eq!(store.read_with(cx, |s, _| s.book(&project_id).unwrap().prs.len()), 1);
    }

    #[gpui_kit::test]
    fn notes_switch_enables_the_project_and_unblocks_editing(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, workspace, paths, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.state.projects[0].id.clone());
        let file = crate::notes::notes_file(&paths.data_dir, &id);
        workspace.update_in(cx, |w, window, cx| w.open_notes(window, cx));
        let view = workspace.read_with(cx, |w, _| w.notes_views[&id].clone());
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("alt-n");
        assert!(!view.read_with(cx, |v, _| v.is_editing()));
        let switch = cx.update(|window, cx| {
            window.render_frame(cx);
            window.try_find(SharedString::from("enable-project-notes")).unwrap().bounds()
        });
        cx.simulate_click(switch.center(), gpui_kit::Modifiers::default());
        cx.update(|window, cx| window.render_frame(cx));
        assert!(crate::notes::load(&file).unwrap().notes_enabled);
        let disable = cx.update(|window, _| window.try_find(SharedString::from("notes-disable")).unwrap().bounds());
        cx.simulate_click(disable.center(), gpui_kit::Modifiers::default());
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(crate::notes::load(&file).unwrap().notes_enabled);
        cx.simulate_keystrokes("alt-n");
        assert!(view.read_with(cx, |v, _| v.is_editing()));
    }

    #[gpui_kit::test]
    fn notes_open_from_their_shortcut_start_threads_and_outlive_their_project(cx: &mut TestAppContext) {
        use crate::notes::{Author, NewNote, NoteStatus, Source};
        use crate::notes_view::NotesEvent;
        use std::path::Path;
        let (window, workspace, paths, project) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let (project_id, first) =
            workspace.read_with(cx, |w, _| (w.state.projects[0].id.clone(), w.active.clone().unwrap()));
        let store = workspace.read_with(cx, |w, _| w.notes.clone());

        // A note Claude wrote in the first thread, as the notes server would.
        let file = crate::notes::notes_file(&paths.data_dir, &project_id);
        let source = Source { thread: Some(first.clone()), prompt: Some(1), ..Default::default() };
        crate::notes::update(&file, "demo-project", &project, |b| {
            b.notes_enabled = true;
            b.add(NewNote {
                title: "Prune list".into(),
                author: Author::Agent,
                source: Some(source),
                ..Default::default()
            })
        })
        .unwrap();
        store.update(cx, |s, cx| s.edit(&project_id, "", Path::new(""), |_| (), cx));
        assert_eq!(store.read_with(cx, |s, _| s.pending(&project_id)), 1, "the sidebar counts it");

        // Ctrl+Shift+N opens the notes tab, once.
        cx.simulate_keystrokes("ctrl-shift-n");
        let panes = workspace.read_with(cx, |w, _| w.panes.get(&project_id).cloned().unwrap());
        assert!(panes.read_with(cx, |p, _| p.notes_are_showing()), "the notes open as a tab");
        workspace.update_in(cx, |w, window, cx| w.open_notes(window, cx));
        assert!(panes.read_with(cx, |p, cx| p.snapshot(cx)).is_some_and(|l| {
            l.tabs
                .iter()
                .filter(|t| **t == crate::store::SplitLayout::Pane { view: crate::store::TabState::Notes })
                .count()
                == 1
        }));
        cx.update(|window, cx| window.render_frame(cx));

        // A note written in the tab, from the keyboard.
        let notes = workspace.read_with(cx, |w, _| w.notes_views.get(&project_id).cloned().unwrap());
        cx.simulate_keystrokes("alt-n");
        assert!(notes.read_with(cx, |n, _| n.is_editing()));
        cx.simulate_input("Fix the flaky test");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-enter");
        assert!(!notes.read_with(cx, |n, _| n.is_editing()));
        let book = store.read_with(cx, |s, _| s.book(&project_id).cloned().unwrap());
        let mine = book.get(2).expect("saved as #2");
        assert_eq!((mine.title.as_str(), mine.author), ("Fix the flaky test", Author::User));
        assert_eq!(notes.read_with(cx, |n, _| n.selected()), Some(2));

        // Work on this: a new thread with the note in its prompt box, and the note in progress.
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("down");
        assert_eq!(notes.read_with(cx, |n, _| n.selected()), Some(1));
        cx.simulate_keystrokes("alt-w");
        let worker = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        assert_ne!(worker, first);
        let thread = workspace.read_with(cx, |w, _| w.threads.get(&worker).cloned().unwrap());
        assert!(
            thread.read_with(cx, |t, cx| t.prompt_text(cx)).starts_with("Let's work on project note #1: Prune list")
        );
        let note = store.read_with(cx, |s, _| s.book(&project_id).unwrap().get(1).cloned().unwrap());
        assert_eq!((note.status, note.work_thread.as_deref()), (NoteStatus::Doing, Some(worker.as_str())));

        // Going to where it was written shows that thread.
        notes.update(cx, |_, cx| cx.emit(NotesEvent::OpenThread { thread: first.clone(), prompt: Some(1) }));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first.clone()));

        // Notes left by a removed project are on the cleanup page (Alt+C); Alt+M moves them here.
        let gone = crate::notes::notes_file(&paths.data_dir, "gone-project");
        crate::notes::update(&gone, "Old", Path::new("/nowhere/old"), |b| {
            b.add(NewNote { title: "Port the parser".into(), ..Default::default() })
        })
        .unwrap();
        store.update(cx, |s, cx| s.edit("gone-project", "", Path::new(""), |_| (), cx));
        workspace.update_in(cx, |w, window, cx| w.open_notes(window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("alt-c");
        assert!(notes.read_with(cx, |n, _| n.is_cleaning_up()));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("alt-m");
        assert!(!gone.exists());
        let titles: Vec<String> =
            store.read_with(cx, |s, _| s.book(&project_id).unwrap().notes.iter().map(|n| n.title.clone()).collect());
        assert_eq!(titles.last().map(String::as_str), Some("Port the parser"), "numbered after this project's");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(!notes.read_with(cx, |n, _| n.is_cleaning_up()), "an empty cleanup page closes itself");

        // Removing the project keeps its notes; adding the folder again brings them back.
        workspace.update_in(cx, |w, window, cx| w.remove_project(&project_id, window, cx));
        assert!(file.is_file(), "the notes outlive the project");
        let orphans = store.read_with(cx, |s, _| s.orphans(&[]).len());
        assert_eq!(orphans, 1, "listed for cleanup");
        let again = workspace.update(cx, |w, cx| {
            let id = w.state.add_project(&project).id.clone();
            w.bring_back_notes(&id, cx);
            id
        });
        assert_ne!(again, project_id);
        assert_eq!(store.read_with(cx, |s, _| s.book(&again).map(|b| b.notes.len())), Some(3));
        assert!(!file.exists(), "moved, not copied");
        cx.update(|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn clicking_a_changed_file_opens_its_review_and_view_all_shows_every_file(cx: &mut TestAppContext) {
        let (window, workspace, _, project) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let run = |args: &[&str]| {
            assert!(
                std::process::Command::new("git").arg("-C").arg(&project).args(args).output().unwrap().status.success()
            )
        };
        run(&["init", "-q"]);
        std::fs::write(project.join("notes.md"), "a new file\n").unwrap();
        std::fs::write(project.join("todo.md"), "another\n").unwrap();

        // Changes are read in the background; wait for them to arrive.
        let changes = workspace.update(cx, |w, cx| w.project_changes(cx).unwrap());
        cx.run_until_parked();
        for _ in 0..200 {
            if changes.read_with(cx, |c, _| c.changes.files.len() == 2) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            cx.run_until_parked();
        }
        assert_eq!(changes.read_with(cx, |c, _| c.changes.files[0].path.clone()), "notes.md");
        let shown = |cx: &mut VisualTestContext| {
            changes.read_with(cx, |c, cx| (c.focus.clone(), c.shown().count(), c.diff.read(cx).files().len()))
        };

        // The status column (and its file list) shows even while the thread is on its intro.
        // A file opens the review of just that file.
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("change-0"), cx);
        });
        let panes = workspace.read_with(cx, |w, _| w.panes.values().next().cloned().unwrap());
        assert!(panes.read_with(cx, |p, _| p.review_is_showing()), "the review opens as a tab");
        assert_eq!(shown(cx), (Some("notes.md".into()), 1, 1));

        // View all shows (and summarizes) every file.
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("review-changes"), cx);
        });
        assert_eq!(shown(cx), (None, 2, 2));

        // Ctrl+W closes it like any tab, and the conversation shows again.
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.press("ctrl-w", cx);
        });
        assert!(!panes.read_with(cx, |p, _| p.review_is_showing()));
        assert!(panes.read_with(cx, |p, cx| p.active_thread_id(cx).is_some()));
    }

    #[gpui_kit::test]
    fn the_changed_files_list_adapts_to_the_remaining_height(cx: &mut TestAppContext) {
        let (window, workspace, _, project) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        assert!(
            std::process::Command::new("git").arg("-C").arg(&project).args(["init", "-q"]).status().unwrap().success()
        );
        for ix in 0..30 {
            std::fs::write(project.join(format!("file-{ix:02}.md")), "new\n").unwrap();
        }
        let changes = workspace.update(cx, |w, cx| w.project_changes(cx).unwrap());
        cx.run_until_parked();
        for _ in 0..200 {
            if changes.read_with(cx, |c, _| c.changes.files.len() == 30) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            cx.run_until_parked();
        }
        assert_eq!(changes.read_with(cx, |c, _| c.changes.files.len()), 30);
        let bounds_of = |cx: &mut VisualTestContext, id: &'static str| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from(id)).map(|el| el.bounds())
            })
        };
        cx.simulate_resize(size(px(1400.), px(640.)));
        let row = bounds_of(cx, "change-0").unwrap().size.height;
        let small = bounds_of(cx, "changes-list").unwrap().size.height;
        assert!(small >= row * 2. && small < row * 8., "short list {small:?}, row {row:?}");
        assert!(bounds_of(cx, "overview").unwrap().size.height > small);
        cx.simulate_resize(size(px(1400.), px(1440.)));
        let tall = bounds_of(cx, "changes-list").unwrap();
        assert!(tall.size.height > row * 10., "tall list {tall:?}, row {row:?}");
        assert!(bounds_of(cx, "change-29").unwrap().origin.y > tall.bottom());
    }

    #[gpui_kit::test]
    fn line_comments_on_the_review_go_to_the_agents_prompt_box(cx: &mut TestAppContext) {
        use gpui_kit::component::diff::{DiffLineRange, DiffSide};
        let (window, workspace, _, project) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        assert!(
            std::process::Command::new("git").arg("-C").arg(&project).args(["init", "-q"]).status().unwrap().success()
        );
        std::fs::write(project.join("notes.md"), "a new file\nsecond line\n").unwrap();
        let changes = workspace.update(cx, |w, cx| w.project_changes(cx).unwrap());
        cx.run_until_parked();
        for _ in 0..200 {
            if changes.read_with(cx, |c, _| c.changes.files.len() == 1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            cx.run_until_parked();
        }
        workspace.update_in(cx, |w, window, cx| w.open_review(None, window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        let review = workspace.read_with(cx, |w, _| w.reviews.values().next().cloned().unwrap());

        // Lines picked in the diff (Shift+↓ there), then Enter opens a comment on them; Ctrl+Enter
        // keeps it, and the keyboard goes back to the diff.
        changes.update(cx, |c, cx| {
            let range = DiffLineRange::new("notes.md", DiffSide::Modified, 1, 2);
            c.diff.update(cx, |d, cx| d.set_selected_lines(Some(range), cx));
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("Say what this file is for");
        cx.simulate_keystrokes("ctrl-enter");
        cx.update(|window, cx| window.render_frame(cx));
        let notes = review.read_with(cx, |r, _| r.notes.clone());
        assert_eq!(notes.len(), 1);
        assert_eq!((notes[0].start, notes[0].line), (1, 2));
        assert_eq!(notes[0].quoted, "a new file\nsecond line");
        assert_eq!(notes[0].body, "Say what this file is for");

        // Esc drops a comment being written; Delete removes the selected line's comment.
        changes.update(cx, |c, cx| {
            let range = DiffLineRange::new("notes.md", DiffSide::Modified, 1, 1);
            c.diff.update(cx, |d, cx| d.set_selected_lines(Some(range), cx));
        });
        cx.simulate_keystrokes("enter");
        cx.simulate_input("Never mind");
        cx.simulate_keystrokes("escape");
        assert_eq!(review.read_with(cx, |r, _| r.notes.len()), 1, "nothing added");
        cx.simulate_keystrokes("delete");
        assert!(review.read_with(cx, |r, _| r.notes.is_empty()));
        review.update(cx, |r, _| r.notes = notes.clone());

        // Ctrl+Enter in the diff sends them to the agent's prompt box as one chip.
        cx.simulate_keystrokes("ctrl-enter");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(review.read_with(cx, |r, _| r.notes.is_empty()), "handed over");
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let (labels, texts) = thread.read_with(cx, |t, _| t.quote_parts());
        assert_eq!(labels, ["Review comment · notes.md"]);
        assert!(texts[0].contains("notes.md:1-2\n```\na new file\nsecond line\n```\nSay what this file is for"));
        let focused = cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "the caret is in the prompt box");
    }

    #[gpui_kit::test]
    fn the_settings_modal_turns_on_the_transparent_sidebar_and_saves_it(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| cx.set_global(crate::settings::Settings::default()));
        assert!(!workspace.read_with(cx, |w, _| w.window_transparent), "starts opaque by default");
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
        });
        cx.simulate_keystrokes("ctrl-,");
        cx.run_until_parked();
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "the shortcut opens the modal");
        // General -> Accounts -> Models -> Appearance: Ctrl+PageDown three times moves to Appearance.
        cx.simulate_keystrokes("ctrl-pagedown ctrl-pagedown ctrl-pagedown");
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("transparent-sidebar"), cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
        let settings = cx.update(|_, cx| cx.global::<crate::settings::Settings>().clone());
        assert!(settings.transparent_sidebar);
        assert!(workspace.read_with(cx, |w, _| w.window_transparent), "switches window surface to transparent");
        assert_eq!(settings.sidebar_alpha(false), 0.8);
        assert_eq!(crate::settings::Settings::load(&paths), settings, "the change was saved");
    }

    #[gpui_kit::test]
    fn fonts_are_picked_from_the_keyboard(cx: &mut TestAppContext) {
        use crate::settings_view::FontKind;
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| cx.set_global(crate::settings::Settings::default()));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-,");
        let view = workspace.read_with(cx, |w, _| w.settings_view.clone()).and_then(|v| v.upgrade()).unwrap();
        let mono =
            |cx: &mut VisualTestContext| cx.update(|_, cx| cx.global::<crate::settings::Settings>().mono_font.clone());
        // Appearance (tab 3): Follow theme, Interface font, Monospace font.
        cx.simulate_keystrokes("ctrl-pagedown ctrl-pagedown ctrl-pagedown down down enter");
        assert_eq!(view.read_with(cx, |v, _| v.picking_font()), Some(FontKind::Mono), "Enter opens the list");
        cx.simulate_input("r ");
        assert_eq!(view.read_with(cx, |v, _| v.picking_font()), Some(FontKind::Mono), "R and Space are typed");
        cx.simulate_keystrokes("escape");
        assert_eq!(view.read_with(cx, |v, _| v.picking_font()), None, "Escape goes back to the rows");
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "and leaves the dialog open");

        // The test platform has no fonts; give it two.
        let first = "Fira Mono".to_string();
        cx.update(|_, cx| {
            let names: std::rc::Rc<[String]> = [first.clone(), "Iosevka".to_string()].into();
            let families = crate::fonts::Families { installed: names.clone(), ui: names.clone(), mono: Some(names) };
            cx.set_global(families);
        });
        // The list starts on the default; Down and Enter use the first family.
        cx.simulate_keystrokes("enter down enter");
        assert_eq!(view.read_with(cx, |v, _| v.picking_font()), None);
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "Enter doesn't close the dialog");
        assert_eq!(mono(cx), Some(first.clone()));
        assert_eq!(crate::settings::Settings::load(&paths).mono_font, Some(first.clone()), "saved");
        assert_eq!(
            cx.update(|_, cx| gpui_kit::component::ActiveTheme::theme(cx).mono_font_family.to_string()),
            first,
            "and drawn with"
        );
        cx.simulate_keystrokes("backspace");
        assert_eq!(mono(cx), None, "Backspace gives back the default");
        // Typing filters the list: "iose" leaves only Iosevka.
        cx.simulate_keystrokes("enter");
        cx.simulate_input("iose");
        cx.simulate_keystrokes("enter");
        assert_eq!(mono(cx).as_deref(), Some("Iosevka"));
        cx.simulate_keystrokes("left");
        assert_eq!(mono(cx), Some(first.clone()), "Left steps to the family before");
        cx.simulate_keystrokes("left");
        assert_eq!(mono(cx), None, "Left steps back to the default");
        let default = cx.update(|_, cx| crate::fonts::defaults(cx).mono);
        assert_eq!(cx.update(|_, cx| gpui_kit::component::ActiveTheme::theme(cx).mono_font_family.clone()), default);
    }

    #[gpui_kit::test]
    fn composer_menu_actions_switch_the_account_and_set_project_defaults(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        // The test machine may have one account; add a second so there's something to switch to.
        workspace.update(cx, |w, cx| {
            w.accounts.accounts.push(crate::store::Account {
                id: "work".into(),
                name: "Work".into(),
                config_dir: Some("/tmp/tj-work".into()),
                expected: None,
            });
            w.refresh_menus(cx);
        });
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        assert!(thread.read_with(cx, |t, _| t.menus.accounts.iter().any(|(id, _)| id == "work")));

        thread.update(cx, |_, cx| cx.emit(crate::thread::ThreadAction::SwitchAccount("work".into())));
        cx.run_until_parked();
        assert_eq!(thread.read_with(cx, |t, _| t.account_id.clone()), "work");

        thread.update(cx, |t, cx| t.set_mode(crate::agent::PermissionMode::AcceptEdits, cx));
        thread.update(cx, |_, cx| cx.emit(crate::thread::ThreadAction::MakeModeDefault));
        thread.update(cx, |_, cx| cx.emit(crate::thread::ThreadAction::MakeAccountDefault));
        cx.run_until_parked();
        let saved = State::load(&paths).unwrap();
        assert_eq!(saved.projects[0].mode, Some(crate::agent::PermissionMode::AcceptEdits));
        assert_eq!(saved.projects[0].account.as_deref(), Some("work"));
        let menus = thread.read_with(cx, |t, _| t.menus.clone());
        assert_eq!(menus.project_account, "work", "the menus learn the new defaults");
        assert_eq!(menus.project_mode, crate::agent::PermissionMode::AcceptEdits);
    }

    #[gpui_kit::test]
    fn a_split_stays_in_its_tab_and_the_tab_is_named_after_its_focused_pane(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let panes = workspace.read_with(cx, |w, _| w.panes.values().next().cloned().unwrap());
        assert_eq!(panes.read_with(cx, |p, _| p.shape()), vec![1], "a new project starts with just its conversation");
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(SharedString::from("header-tab-0")).is_some(), "the agent is a tab in the top bar");
            window.click(SharedString::from("header-new-terminal"), cx);
            window.render_frame(cx);
            assert!(window.try_find(SharedString::from("header-tab-1")).is_some(), "a terminal gets a tab of its own");
            window.click(SharedString::from("header-split-right"), cx);
            window.render_frame(cx);
            assert!(window.try_find(SharedString::from("header-tab-1")).is_some(), "split, the tabs stay");
            assert!(window.try_find(SharedString::from("header-tab-2")).is_none(), "and the split adds none");
        });
        assert_eq!(panes.read_with(cx, |p, _| p.shape()), vec![1, 2], "the split lives in the terminal's tab");

        cx.update(|window, cx| window.click(SharedString::from("header-tab-0"), cx));
        assert_eq!(panes.read_with(cx, |p, _| p.active_tab()), 0);
        assert!(panes.read_with(cx, |p, cx| p.active_thread_id(cx)).is_some(), "the agent's tab shows just the agent");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.debug_bounds("divider-").is_none(), "with no split in it");

        let split_pane = cx.update(|window, cx| {
            window.click(SharedString::from("header-tab-1"), cx);
            window.render_frame(cx);
            panes.read(cx).focused_pane()
        });
        assert!(cx.debug_bounds("divider-").is_some(), "back on the terminal's tab, the split is there");
        cx.update(|window, cx| panes.update(cx, |p, cx| p.focus_direction(-1.0, 0.0, window, cx)));
        assert_ne!(panes.read_with(cx, |p, _| p.focused_pane()), split_pane, "focus moves within the tab");
        assert_eq!(panes.read_with(cx, |p, _| p.active_tab()), 1);
    }

    #[gpui_kit::test]
    fn the_sidebar_folds_away_from_the_top_bar_or_ctrl_shift_s_and_stays_so(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let collapsed = |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.state.sidebar_collapsed);
        assert!(!collapsed(cx), "the sidebar starts out shown");
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("header-sidebar"), cx);
        });
        assert!(collapsed(cx), "the top bar's button hides it");
        assert!(State::load(&paths).unwrap().sidebar_collapsed, "and that's saved");
        cx.simulate_keystrokes("ctrl-shift-s");
        assert!(!collapsed(cx), "Ctrl+Shift+S brings it back");
        cx.simulate_keystrokes("ctrl-shift-s");
        assert!(collapsed(cx), "and hides it again");
    }

    #[gpui_kit::test]
    fn checkout_shows_a_provider_only_while_an_idle_harness_is_live(cx: &mut TestAppContext) {
        let (window, workspace, _, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let check = |expected: bool, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                assert!(window.try_find(SharedString::from(format!("checkout-{}", root.display()))).is_some());
                let mark = SharedString::from(format!("checkout-agent-{}", root.display()));
                assert_eq!(window.try_find(mark).is_some(), expected);
            });
        };
        check(false, cx);
        thread.update(cx, |t, cx| {
            t.attach_scripted(crate::agent::ScriptedAgent::start(Vec::new()).0);
            cx.emit(super::ThreadChanged);
        });
        check(true, cx);
        let other = root.with_file_name("other-project");
        std::fs::create_dir_all(&other).unwrap();
        workspace.update_in(cx, |w, window, cx| w.add_project(&other, window, cx));
        check(true, cx);
        thread.update(cx, |t, cx| t.handle(super::AgentEvent::Exited { code: Some(0), stderr: String::new() }, cx));
        check(false, cx);
    }

    #[gpui_kit::test]
    fn running_session_replaces_its_checkout_row_until_idle(cx: &mut TestAppContext) {
        let (window, workspace, _, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (id, thread) = workspace.read_with(cx, |w, _| (w.active.clone().unwrap(), w.active_thread().unwrap()));
        for (running, switch_project) in [(false, false), (true, false), (true, true), (false, false)] {
            if switch_project {
                let other = root.with_file_name("other-project");
                std::fs::create_dir_all(&other).unwrap();
                workspace.update_in(cx, |w, window, cx| w.add_project(&other, window, cx));
                workspace.read_with(cx, |w, _| assert_ne!(w.active.as_ref(), Some(&id)));
            }
            thread.update(cx, |t, cx| {
                t.status = if running { super::Status::Running } else { super::Status::Idle };
                cx.notify();
            });
            workspace.update(cx, |_, cx| cx.notify());
            cx.update(|window, cx| {
                window.render_frame(cx);
                let checkout = SharedString::from(format!("checkout-{}", root.display()));
                assert_eq!(window.try_find(checkout).is_some(), !running);
                assert_eq!(window.try_find(SharedString::from(format!("thread-{id}"))).is_some(), running);
            });
        }
    }

    #[gpui_kit::test]
    fn a_question_and_completion_on_one_branch_share_one_row(cx: &mut TestAppContext) {
        let (window, workspace, _, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (_, first, second) = two_threads(&workspace, cx);
        let other = root.with_file_name("other-project");
        std::fs::create_dir_all(&other).unwrap();
        workspace.update_in(cx, |w, window, cx| {
            w.add_project(&other, window, cx);
            for (id, kind) in [(&first, super::AttentionKind::Question), (&second, super::AttentionKind::Finished)] {
                w.needs_you(id, &crate::thread::ThreadNeedsYou { kind, detail: String::new() }, cx);
            }
            w.window_active = true;
        });
        let question = SharedString::from(format!("thread-{first}"));
        let completion = SharedString::from(format!("thread-{second}"));
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.within("sidebar").try_find(completion.clone()).is_none());
            window.within("sidebar").click(question, cx);
            window.render_frame(cx);
            assert!(window.within("sidebar").try_find(completion).is_some());
        });
    }

    #[gpui_kit::test]
    fn unread_completion_shares_checkout_until_opened(cx: &mut TestAppContext) {
        check_unseen_checkout(cx, super::AttentionKind::Finished);
    }

    #[gpui_kit::test]
    fn unread_question_shares_checkout_until_opened(cx: &mut TestAppContext) {
        check_unseen_checkout(cx, super::AttentionKind::Question);
    }

    fn check_unseen_checkout(cx: &mut TestAppContext, kind: super::AttentionKind) {
        let (window, workspace, _, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, view) = workspace.read_with(cx, |w, _| (w.active.clone().unwrap(), w.active_thread().unwrap()));
        let other = root.with_file_name("other-project");
        std::fs::create_dir_all(&other).unwrap();
        workspace.update_in(cx, |w, window, cx| {
            w.window_active = true;
            w.add_project(&other, window, cx);
        });
        view.update(cx, |_, cx| cx.emit(crate::thread::ThreadNeedsYou { kind, detail: "Alert".into() }));
        let checkout = SharedString::from(format!("checkout-{}", root.display()));
        let session = SharedString::from(format!("thread-{first}"));
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(checkout.clone()).is_none());
            window.click(session.clone(), cx);
        });
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(checkout).is_some());
            assert!(window.try_find(session).is_none());
        });
    }

    #[gpui_kit::test]
    fn worktrees_share_a_sidebar_header_and_keep_separate_sessions(cx: &mut TestAppContext) {
        let (window, workspace, _, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        workspace.read_with(cx, |w, _| {
            let groups = w.sidebar_groups();
            assert!(matches!(groups[0].1[0].sidebar_entry(&root), (super::IconName::Folder, _)));
        });
        let linked = root.with_file_name("side tree");
        for args in [
            vec!["init", "-b", "main"],
            vec![
                "-c",
                "user.name=TJ",
                "-c",
                "user.email=tj@example.com",
                "commit",
                "--no-gpg-sign",
                "--allow-empty",
                "-m",
                "initial",
            ],
            vec!["worktree", "add", "-b", "feature/topic", linked.to_str().unwrap()],
        ] {
            let result = std::process::Command::new("git").current_dir(&root).args(args).output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        }
        std::fs::write(linked.join("untracked"), "change").unwrap();
        let trees = super::git_checkouts(&root);
        use super::CheckoutStatus::*;
        assert_eq!(trees[0].indicator(false), Unpushed);
        assert_eq!(trees[1].indicator(false), Dirty);
        assert_eq!(trees[0].indicator(true), Clean);
        assert_eq!(trees[1].indicator(true), Clean);
        assert_eq!(trees, super::git_checkouts(&linked));
        assert!(matches!(trees[0].sidebar_entry(&root), (super::IconName::GitBranch, label) if label == "main"));
        assert!(
            matches!(trees[1].sidebar_entry(&root), (super::IconName::GitFork, label) if label == "feature/topic · side tree")
        );
        let first = workspace.update(cx, |w, cx| {
            w.checkouts.insert(root.clone(), trees);
            cx.notify();
            w.active.clone()
        });
        let click = |path: &std::path::Path, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.click(SharedString::from(format!("checkout-{}", path.display())), cx);
            });
        };
        click(&linked, cx);
        workspace.read_with(cx, |w, _| {
            assert_eq!(w.active_project().unwrap().path, linked);
            assert_ne!(w.active, first);
            assert_eq!(w.sidebar_groups().len(), 1);
        });
        let header = workspace.read_with(cx, |w, _| w.sidebar_groups()[0].0.id.clone());
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from(format!("new-thread-{header}")), cx);
        });
        assert_eq!(workspace.read_with(cx, |w, _| w.active_project().unwrap().path.clone()), linked);
        click(&root, cx);
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), first);

        // The switcher lists the same rows under the same header, and opens a worktree as its row does.
        let rows = workspace.read_with(cx, |w, _| {
            w.switcher_entries().into_iter().map(|e| (e.kind, e.title, e.current)).collect::<Vec<_>>()
        });
        use crate::switcher::EntryKind;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0].0, EntryKind::Project);
        assert_eq!(rows[1], (EntryKind::Checkout, "main".to_string(), true));
        assert_eq!(rows[2], (EntryKind::Checkout, "feature/topic · side tree".to_string(), false));
        cx.simulate_keystrokes("ctrl-space");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("topic");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(workspace.read_with(cx, |w, _| w.active_project().unwrap().path.clone()), linked);
    }

    #[test]
    fn branch_and_display_path() {
        let root = std::env::temp_dir().join(format!("tj-branch-{}", new_id()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/feat/intro\n").unwrap();
        assert_eq!(super::git_branch(&root).as_deref(), Some("feat/intro"));
        std::fs::write(root.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(super::git_branch(&root).as_deref(), Some("0123456"), "detached shows the short commit");

        let worktree = root.join("wt");
        std::fs::create_dir_all(root.join(".git/worktrees/wt")).unwrap();
        std::fs::write(root.join(".git/worktrees/wt/HEAD"), "ref: refs/heads/side\n").unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), format!("gitdir: {}\n", root.join(".git/worktrees/wt").display()))
            .unwrap();
        assert_eq!(super::git_branch(&worktree).as_deref(), Some("side"));
        assert_eq!(super::git_branch(&std::env::temp_dir().join("tj-no-git-here")), None);

        let home = std::path::Path::new("/home/me");
        assert_eq!(super::display_path(std::path::Path::new("/home/me/Projects/TJ"), home), "~/Projects/TJ");
        assert_eq!(super::display_path(home, home), "~");
        assert_eq!(super::display_path(std::path::Path::new("/srv/x"), home), "/srv/x");
    }

    #[test]
    fn project_initials() {
        assert_eq!(super::initials("SeaBreeze"), "SB");
        assert_eq!(super::initials("my project"), "MP");
        assert_eq!(super::initials("tj"), "TJ");
        assert_eq!(super::initials("nautilus-omarchy"), "NO");
        assert_eq!(super::initials("Vmux"), "VM");
    }

    #[gpui_kit::test]
    fn a_model_made_the_project_default_starts_new_threads(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        thread.update(cx, |t, cx| {
            t.set_model_choice(Some("sonnet".into()), cx);
            t.set_effort(Some("low".into()), cx);
        });
        thread.update(cx, |_, cx| cx.emit(crate::thread::ThreadAction::MakeModelDefault));
        cx.run_until_parked();
        let saved = State::load(&paths).unwrap();
        assert_eq!(saved.projects[0].model.as_deref(), Some("sonnet"));
        assert_eq!(saved.projects[0].effort.as_deref(), Some("low"));
        assert_eq!(saved.projects[0].threads[0].model, None, "matching the project, the thread keeps no override");

        let project_id = saved.projects[0].id.clone();
        workspace.update_in(cx, |w, window, cx| w.new_thread(&project_id, window, cx));
        let (model, effort) = workspace.read_with(cx, |w, cx| {
            let t = w.active_thread().unwrap().read(cx);
            (t.model_choice.clone(), t.effort.clone())
        });
        assert_eq!((model.as_deref(), effort.as_deref()), (Some("sonnet"), Some("low")));
    }

    #[gpui_kit::test]
    fn project_defaults_apply_to_new_threads(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        // Make the active thread's account and mode the project's defaults.
        workspace.update(cx, |w, cx| {
            let thread = w.active_thread().unwrap();
            thread.update(cx, |t, cx| t.set_mode(crate::agent::PermissionMode::Plan, cx));
            w.make_project_default_mode(cx);
            w.make_project_default_account(cx);
        });
        let saved = State::load(&paths).unwrap();
        assert_eq!(saved.projects[0].mode, Some(crate::agent::PermissionMode::Plan));
        assert!(saved.projects[0].account.is_some());

        let project_id = saved.projects[0].id.clone();
        workspace.update_in(cx, |w, window, cx| w.new_thread(&project_id, window, cx));
        let mode = workspace.read_with(cx, |w, cx| w.active_thread().unwrap().read(cx).mode);
        assert_eq!(mode, crate::agent::PermissionMode::Plan);
    }

    /// A second project beside the demo one: (first project id, second project id).
    fn two_projects(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> (String, String) {
        let other = std::env::temp_dir().join(format!("tj-ws-other-{}", new_id()));
        std::fs::create_dir_all(&other).unwrap();
        workspace.update(cx, |w, _| {
            w.state.add_project(&other);
            (w.state.projects[0].id.clone(), w.state.projects[1].id.clone())
        })
    }

    fn shown_project(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
        workspace.read_with(cx, |w, _| w.active_project_id())
    }

    #[gpui_kit::test]
    fn ctrl_alt_n_and_p_move_between_projects_and_ctrl_shift_o_starts_a_thread(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first));

        cx.simulate_keystrokes("ctrl-alt-n");
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "down to the next project");
        let second_thread = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        assert_eq!(workspace.read_with(cx, |w, _| w.state.project(&second).unwrap().threads.len()), 1);
        cx.simulate_keystrokes("ctrl-alt-n");
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first), "and round to the top");
        cx.simulate_keystrokes("ctrl-alt-p");
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "up wraps to the bottom");
        assert_eq!(
            workspace.read_with(cx, |w, _| w.active.clone()),
            Some(second_thread.clone()),
            "coming back shows the thread it was left on"
        );

        let view = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        cx.simulate_keystrokes("ctrl-shift-o");
        view.update_in(cx, |t, window, cx| t.set_prompt("Unsent draft", window, cx));
        cx.simulate_keystrokes("ctrl-shift-o");
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(second_thread.clone()));
        assert_eq!(workspace.read_with(cx, |w, _| w.state.project(&second).unwrap().threads.len()), 1);
        assert_eq!(view.read_with(cx, |t, cx| t.prompt_text(cx)), "Unsent draft");

        view.update(cx, |t, cx| {
            t.handle(crate::agent::AgentEvent::TextStarted, cx);
            t.handle(crate::agent::AgentEvent::TextDelta("Hello".into()), cx);
        });
        cx.simulate_keystrokes("ctrl-shift-o");
        let (active, threads) = workspace
            .read_with(cx, |w, _| (w.active.clone().unwrap(), w.state.project(&second).unwrap().threads.len()));
        assert_ne!(active, second_thread, "a new thread is shown");
        assert_eq!(threads, 2, "in the project on show");
    }

    #[gpui_kit::test]
    fn checkout_keys_follow_sidebar_rows_and_project_keys_skip_sibling_worktrees(cx: &mut TestAppContext) {
        let (window, workspace, _, root) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        let original = workspace.update(cx, |w, _| {
            w.state.new_thread(&first);
            w.active.clone()
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-alt-j");
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), original);

        let a = root.with_file_name("a");
        let b = root.with_file_name("b");
        for path in [&a, &b] {
            std::fs::create_dir_all(path).unwrap();
        }
        workspace.update(cx, |w, _| {
            // Keep the fixture stable when opening a previously unknown worktree.
            w.dirty_checking = true;
            let trees = [&root, &b, &a]
                .into_iter()
                .map(|path| super::Checkout {
                    path: path.clone(),
                    branch: Some("topic".into()),
                    status: super::CheckoutStatus::Clean,
                })
                .collect();
            w.checkouts.insert(root.clone(), trees);
        });
        for (key, expected) in [
            ("ctrl-alt-j", &b),
            ("ctrl-alt-j", &a),
            ("ctrl-alt-j", &root),
            ("ctrl-alt-l", &root),
            ("ctrl-alt-k", &a),
            ("ctrl-alt-k", &b),
        ] {
            cx.simulate_keystrokes(key);
            cx.update(|window, cx| window.render_frame(cx));
            workspace.read_with(cx, |w, _| assert_eq!(&w.active_project().unwrap().path, expected));
        }
        let linked = workspace.read_with(cx, |w, _| w.active.clone());
        cx.simulate_keystrokes("ctrl-alt-n");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx), Some(second));
        cx.simulate_keystrokes("ctrl-alt-p");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), linked);
        cx.simulate_keystrokes("ctrl-alt-k");
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), original);
    }

    #[gpui_kit::test]
    fn stepping_between_projects_scrolls_the_active_project_into_view(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let root = std::env::temp_dir().join(format!("tj-ws-scroll-{}", new_id()));
        let ids: Vec<String> = workspace.update(cx, |w, _| {
            for i in 0..20 {
                let dir = root.join(format!("project-{i:02}"));
                std::fs::create_dir_all(&dir).unwrap();
                let id = w.state.add_project(&dir).id.clone();
                w.state.new_thread(&id);
            }
            w.state.projects.iter().map(|p| p.id.clone()).collect()
        });
        cx.update(|window, cx| window.render_frame(cx));

        let in_view = |ix: usize, cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, _| {
                let viewport = w.sidebar_scroll.bounds();
                let item = w.sidebar_scroll.bounds_for_item(ix).expect("project item bounds");
                let offset = w.sidebar_scroll.offset().y;
                let top = item.top() + offset;
                let bottom = item.bottom() + offset;
                top >= viewport.top() - px(0.5) && bottom <= viewport.bottom() + px(0.5)
            })
        };

        let last = ids.len() - 1;
        assert!(workspace.read_with(cx, |w, _| w.sidebar_scroll.max_offset().y > px(0.)), "list overflows sidebar");
        assert!(!in_view(last, cx), "last project starts off screen");

        // Wrapping up from the first project brings the last project into view.
        cx.simulate_keystrokes("ctrl-alt-p");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&ids[last]));
        assert!(in_view(last, cx), "wrapping to the last project scrolls it into view");
        assert!(!in_view(0, cx), "first project is now scrolled above the viewport");

        // Wrapping down from the last project scrolls back up to the first.
        cx.simulate_keystrokes("ctrl-alt-n");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&ids[0]));
        assert!(in_view(0, cx), "wrapping back to the first project scrolls it into view");

        // Stepping forward through every project keeps each one on screen.
        for (ix, id) in ids.iter().enumerate().skip(1) {
            cx.simulate_keystrokes("ctrl-alt-n");
            cx.update(|window, cx| window.render_frame(cx));
            assert_eq!(shown_project(&workspace, cx).as_ref(), Some(id));
            assert!(in_view(ix, cx), "project {ix} should be in view after ctrl-alt-n");
        }

        // Stepping backward keeps each one on screen too.
        for (ix, id) in ids.iter().enumerate().rev().skip(1) {
            cx.simulate_keystrokes("ctrl-alt-p");
            cx.update(|window, cx| window.render_frame(cx));
            assert_eq!(shown_project(&workspace, cx).as_ref(), Some(id));
            assert!(in_view(ix, cx), "project {ix} should be in view after ctrl-alt-p");
        }
    }

    #[gpui_kit::test]
    fn ctrl_shift_l_brings_back_the_agent_and_its_prompt_box_from_any_pane(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let panes = workspace.read_with(cx, |w, _| w.panes.values().next().cloned().unwrap());
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let on_prompt = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window))
                && panes.read_with(cx, |p, cx| p.active_thread_id(cx).is_some())
        };

        // From another tab.
        cx.simulate_keystrokes("ctrl-shift-g");
        assert!(panes.read_with(cx, |p, _| p.github_is_showing()));
        cx.simulate_keystrokes("ctrl-shift-l");
        assert!(on_prompt(cx), "the agent's tab is on show, its prompt box focused");

        // From a terminal split beside it.
        panes.update_in(cx, |p, window, cx| p.split(crate::store::SplitDirection::Right, window, cx));
        assert!(panes.read_with(cx, |p, _| p.active_terminal().is_some()));
        cx.simulate_keystrokes("ctrl-shift-l");
        assert!(on_prompt(cx), "focus leaves the terminal for the prompt box");

        // A closed agent opens again.
        panes.update_in(cx, |p, window, cx| p.close_tab(window, cx));
        assert!(!panes.read_with(cx, |p, _| p.agent_on_show()));
        cx.simulate_keystrokes("ctrl-shift-l");
        assert!(on_prompt(cx), "the agent comes back in a tab of its own");
    }

    #[gpui_kit::test]
    fn ctrl_alt_a_sends_a_terminals_selection_to_the_agents_prompt_box(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        let panes = workspace.read_with(cx, |w, _| w.panes.values().next().cloned().unwrap());
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        panes.update_in(cx, |p, window, cx| p.split(crate::store::SplitDirection::Right, window, cx));
        let term = panes.read_with(cx, |p, _| p.active_terminal().unwrap());
        term.update(cx, |t, _| t.show_and_select(b"$ cargo test\r\nerror[E0308]: mismatched types", 0..2));
        cx.update(|window, cx| window.render_frame(cx));

        cx.simulate_keystrokes("ctrl-alt-a");
        let (labels, texts) = thread.read_with(cx, |t, _| t.quote_parts());
        assert_eq!(labels, ["Terminal · 2 lines"]);
        assert!(texts[0].contains("```\n$ cargo test\nerror[E0308]: mismatched types\n```"), "{texts:?}");
        let focused = cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "the caret is in the prompt box");
    }

    #[gpui_kit::test]
    fn moving_to_a_project_by_keyboard_takes_its_threads_mark_off(cx: &mut TestAppContext) {
        use crate::attention::AttentionKind;
        use crate::thread::ThreadNeedsYou;
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (_, second) = two_projects(&workspace, cx);
        cx.update(|window, cx| window.render_frame(cx));
        workspace.update(cx, |w, _| w.window_active = true);
        // Open the second project once, so coming back to it shows the thread it was left on.
        cx.simulate_keystrokes("ctrl-alt-n");
        let thread = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        cx.simulate_keystrokes("ctrl-alt-p");

        let view = workspace.read_with(cx, |w, _| w.threads[&thread].clone());
        view.update(cx, |_, cx| cx.emit(ThreadNeedsYou { kind: AttentionKind::Question, detail: String::new() }));
        let unseen = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, _| w.state.thread(&thread).unwrap().1.unseen.as_ref().map(|a| a.kind))
        };
        assert_eq!(unseen(cx), Some(AttentionKind::Question), "marked while another project is on show");

        cx.simulate_keystrokes("ctrl-alt-n");
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second));
        assert_eq!(unseen(cx), None, "looked at once its project is shown again");
    }

    #[gpui_kit::test]
    fn a_rebound_shortcut_takes_effect_at_once_and_is_saved(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        cx.update(|window, cx| window.render_frame(cx));
        workspace.update(cx, |w, cx| {
            w.update_settings(cx, |s| {
                crate::keybindings::assign(&mut s.keybindings, "next_project", "ctrl-alt-y");
            })
        });
        cx.simulate_keystrokes("ctrl-alt-n");
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first), "the old key does nothing now");
        cx.simulate_keystrokes("ctrl-alt-y");
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "the new one moves on");
        let saved = crate::settings::Settings::load(&paths);
        assert_eq!(saved.keybindings.get("next_project"), Some(&vec!["ctrl-alt-y".to_string()]));
        let tip = cx.update(|_, cx| crate::keybindings::tooltip("Next", "next_project", cx));
        assert_eq!(tip, "Next (Ctrl+Alt+Y)");
    }

    #[gpui_kit::test]
    fn a_background_job_is_moved_to_another_model_from_the_models_tab(cx: &mut TestAppContext) {
        use crate::helper::{Choice, Job};
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-,");
        let options = workspace.read_with(cx, |w, _| w.helper_options());
        let default = options.iter().position(|o| o.choice == Choice::default()).expect("Haiku is offered");
        // Models is tab 2 (General -> Accounts -> Models). The first row is the thread overview;
        // Enter moves it to the next model in its menu.
        cx.simulate_keystrokes("ctrl-pagedown ctrl-pagedown enter");
        let saved = crate::settings::Settings::load(&paths);
        assert_eq!(saved.helper(Job::Overview), options[default + 1].choice);
        assert_eq!(saved.helper(Job::Labels), Choice::default(), "the other jobs keep theirs");
        // Left goes back, and the default isn't written down.
        cx.simulate_keystrokes("left");
        assert!(crate::settings::Settings::load(&paths).helper_models.is_empty());
    }

    #[gpui_kit::test]
    fn a_shortcut_is_recorded_from_the_keybindings_tab(cx: &mut TestAppContext) {
        let (window, workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-,");
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "Ctrl+, opens settings");
        let view = workspace.read_with(cx, |w, _| w.settings_view.clone()).and_then(|v| v.upgrade()).unwrap();
        // Keybindings is tab 4 (General -> Accounts -> Models -> Appearance -> Keybindings).
        cx.simulate_keystrokes("ctrl-pagedown ctrl-pagedown ctrl-pagedown ctrl-pagedown");
        // The first row is "Next project"; Enter waits for its new key.
        cx.simulate_keystrokes("enter");
        assert_eq!(view.read_with(cx, |v, _| v.recording()), Some("next_project"));
        cx.simulate_keystrokes("shift-k");
        assert_eq!(
            view.read_with(cx, |v, _| v.recording()),
            Some("next_project"),
            "a key without Ctrl or Alt is refused"
        );
        cx.simulate_keystrokes("ctrl-alt-z");
        assert_eq!(view.read_with(cx, |v, _| v.recording()), None);
        let saved = crate::settings::Settings::load(&paths);
        assert_eq!(saved.keybindings.get("next_project"), Some(&vec!["ctrl-alt-z".to_string()]));
        assert!(
            cx.update(gpui_kit::component::WindowExt::has_active_dialog),
            "the key went to the recorder, not the app"
        );
        // R gives the default back.
        cx.simulate_keystrokes("r");
        assert!(crate::settings::Settings::load(&paths).keybindings.is_empty());
    }

    #[gpui_kit::test]
    fn ctrl_space_finds_a_project_or_a_checkout(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (project_id, _, second) = two_threads(&workspace, cx);
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(second.clone()));

        // The list: the project, then its checkouts, as the sidebar lists them; no sessions.
        let kinds =
            workspace.read_with(cx, |w, _| w.switcher_entries().into_iter().map(|e| e.kind).collect::<Vec<_>>());
        assert_eq!(kinds, [crate::switcher::EntryKind::Project, crate::switcher::EntryKind::Checkout]);
        // Picking the checkout comes back to the session it last showed.
        cx.simulate_keystrokes("ctrl-space");
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog));
        cx.simulate_keystrokes("down enter");
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog), "opening closes it");
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(second), "the session on show stays");
        let threads = workspace.read_with(cx, |w, _| w.state.project(&project_id).unwrap().threads.len());
        assert_eq!(threads, 2, "no new thread");

        // Picking the project starts a new thread in it.
        cx.simulate_keystrokes("ctrl-space");
        cx.simulate_input("demo");
        cx.simulate_keystrokes("enter");
        let threads = workspace.read_with(cx, |w, _| w.state.project(&project_id).unwrap().threads.len());
        assert_eq!(threads, 3);
    }

    #[gpui_kit::test]
    fn update_button_appears_next_to_settings_and_opens_terminal_modal(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let bounds_of = |cx: &mut VisualTestContext, id: &'static str| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from(id)).map(|el| el.bounds())
            })
        };

        assert!(bounds_of(cx, "update-button").is_none(), "hidden without an update");

        let sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string();
        workspace.update(cx, |w, cx| {
            w.update_shell_override = Some(alacritty_terminal::tty::Shell::new("sleep".into(), vec!["60".into()]));
            w.available_update = Some(crate::update::Update {
                remote_name: "origin".into(),
                remote_sha: sha.clone(),
                ahead_by: Some(2),
                latest_subject: Some("New release".into()),
            });
            cx.notify();
        });

        let update_bounds = bounds_of(cx, "update-button").expect("update button shown");
        let menu_bounds = bounds_of(cx, "app-menu").expect("menu button shown");
        assert!(
            update_bounds.right() <= menu_bounds.left(),
            "update button sits immediately left of the menu: update={update_bounds:?}, menu={menu_bounds:?}"
        );
        assert!(
            (f32::from(update_bounds.top()) - f32::from(menu_bounds.top())).abs() < 2.0,
            "update and menu buttons align vertically"
        );

        cx.update(|window, cx| window.click(SharedString::from("update-button"), cx));
        assert!(cx.update(gpui_kit::component::WindowExt::has_active_dialog), "clicking opens update modal");
        assert!(bounds_of(cx, "update-modal").is_some(), "update modal renders");

        cx.update(|window, cx| window.click(SharedString::from("update-close"), cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert!(!cx.update(gpui_kit::component::WindowExt::has_active_dialog), "Close dismisses the modal");

        workspace.update(cx, |w, cx| w.mark_update_installed(sha, cx));
        assert!(bounds_of(cx, "update-button").is_none(), "installing the update hides the button");
    }

    /// The sidebar's Add project button opens the path dialog in the current project's folder:
    /// typing filters its neighbours, Down fills one in, `/` steps into it, Enter adds it, and a
    /// new name is created.
    #[gpui_kit::test]
    fn the_add_project_dialog_lists_neighbours_and_creates_new_folders(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, workspace, _, project) = open(cx);
        let root = project.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(root.join("alpha/inner")).unwrap();
        std::fs::create_dir(root.join("beta")).unwrap();
        let cx = &mut VisualTestContext::from_window(window, cx);
        let added = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |w, _| w.state.projects.iter().map(|p| p.path.clone()).collect::<Vec<_>>())
        };

        let button = cx
            .update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from("add-project")).map(|el| el.bounds())
            })
            .expect("the Add project button");
        cx.simulate_click(button.center(), gpui_kit::Modifiers::default());
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "the dialog opens, not the file picker");

        // The path starts at the project's folder: `al` + Down fills in alpha, `/` steps in.
        cx.simulate_input("al");
        cx.simulate_keystrokes("down /");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("down");
        // alpha/inner is picked: the first Enter takes it, the second adds it.
        cx.simulate_keystrokes("enter");
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "the first Enter only takes the pick");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(added(cx).contains(&root.join("alpha/inner")), "added: {:?}", added(cx));

        // A name that isn't there yet is created, then added.
        workspace.update_in(cx, |w, window, cx| w.add_project_dialog(window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("fresh");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(root.join("alpha/fresh").is_dir(), "created beside the current project, alpha/inner");
        assert!(added(cx).contains(&root.join("alpha/fresh")));
        std::fs::remove_dir_all(root).ok();
    }

    #[gpui_kit::test]
    fn project_commands_are_keyboard_editable_and_persist_locally(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, workspace, paths, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let id = workspace.read_with(cx, |w, _| w.active_project_id().unwrap());
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-alt-u");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_input("cargo run");
        cx.simulate_keystrokes("alt-2");
        cx.simulate_input("cargo fetch");
        cx.simulate_keystrokes("alt-3");
        cx.simulate_input("cargo test");
        cx.simulate_keystrokes("alt-enter");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        let state = State::load(&paths).unwrap();
        let commands = &state.commands[&id];
        assert_eq!(commands.run, "cargo run");
        assert_eq!(commands.setup, "cargo fetch");
        assert_eq!(commands.checks, "cargo test");
        assert!(!serde_json::to_string(&state.projects).unwrap().contains("cargo test"));
    }

    #[gpui_kit::test]
    fn commit_dialog_commits_selected_paths_from_the_keyboard(cx: &mut TestAppContext) {
        use std::process::Command;
        let (window, _, _, project) = open_quiet(cx);
        let git = |args: &[&str]| {
            let out = Command::new("git").current_dir(&project).args(args).output().unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(project.join("a"), "selected").unwrap();
        std::fs::write(project.join("b"), "excluded").unwrap();
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-alt-c");
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("alt-space alt-1");
        cx.simulate_input("feature");
        cx.simulate_keystrokes("alt-3");
        cx.simulate_input("Add selected file");
        cx.simulate_keystrokes("alt-enter");
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(git(&["branch", "--show-current"]).trim(), "feature");
        assert_eq!(git(&["ls-files"]).trim(), "a");
        assert_eq!(git(&["log", "-1", "--format=%s"]).trim(), "Add selected file");
    }

    #[gpui_kit::test]
    fn ctrl_shift_p_opens_the_add_project_dialog(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, workspace, _, project) = open(cx);
        let root = project.parent().unwrap().to_path_buf();
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.render_frame(cx));

        let tip = cx.update(|_, cx| crate::keybindings::tooltip("Add project", "add_project", cx));
        assert_eq!(tip, "Add project (Ctrl+Shift+P)");

        cx.simulate_keystrokes("ctrl-shift-p");
        cx.update(|window, cx| window.render_frame(cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "Ctrl+Shift+P opens the dialog");

        cx.simulate_input("via-shortcut");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        let added = workspace.read_with(cx, |w, _| w.state.projects.iter().map(|p| p.path.clone()).collect::<Vec<_>>());
        assert!(added.contains(&root.join("via-shortcut")), "added: {added:?}");
        std::fs::remove_dir_all(root).ok();
    }

    #[gpui_kit::test]
    fn usage_auto_refreshes_when_stale_and_on_manual_button_click(cx: &mut TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let calls = Arc::new(AtomicUsize::new(0));
        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls_for_fetch = calls.clone();
        let fail_for_fetch = fail_next.clone();
        workspace.update(cx, |w, _| {
            w.usage_fetcher = Some(Arc::new(move |_agent, _key| {
                let n = calls_for_fetch.fetch_add(1, Ordering::SeqCst) + 1;
                if fail_for_fetch.load(Ordering::SeqCst) {
                    anyhow::bail!("offline");
                }
                Ok(crate::agent::claude::UsageSnapshot {
                    plan: Some("max".into()),
                    windows: Some(vec![crate::agent::UsageWindow {
                        id: "five_hour".into(),
                        utilization: (n as f64) * 0.1,
                        ..Default::default()
                    }]),
                })
            }));
        });
        let usage_key = workspace.read_with(cx, |w, cx| w.active_thread().unwrap().read(cx).usage_key());
        let now = chrono::Utc::now().timestamp();

        // Fresh reading (1 minute old, threshold 15 minutes): auto-refresh stays quiet.
        cx.update(|_, cx| {
            crate::usage::Usage::update(cx, &usage_key, |u| {
                u.updated_at = Some(now - 60);
                u.replace(vec![crate::agent::UsageWindow {
                    id: "five_hour".into(),
                    utilization: 0.05,
                    ..Default::default()
                }]);
            });
        });
        workspace.update(cx, |w, cx| w.maybe_refresh_active_usage(cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "fresh reading is not refreshed");

        // Stale reading (20 minutes old, threshold 15 minutes): auto-refresh pulls new numbers.
        cx.update(|_, cx| {
            crate::usage::Usage::update(cx, &usage_key, |u| u.updated_at = Some(now - 20 * 60));
        });
        workspace.update(cx, |w, cx| w.maybe_refresh_active_usage(cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let usage = cx.update(|_, cx| crate::usage::Usage::get(cx, &usage_key).cloned().unwrap());
        assert_eq!(usage.plan.as_deref(), Some("max"));
        assert!((usage.windows[0].utilization - 0.1).abs() < 1e-6);
        assert!(usage.updated_at.is_some_and(|at| at >= now));
        assert!(!cx.update(|_, cx| crate::usage::Usage::is_refreshing(cx, &usage_key)));

        // Threshold 0 (Off): stale reading does not auto-refresh.
        workspace.update(cx, |w, cx| w.update_settings(cx, |s| s.usage_refresh_minutes = 0));
        cx.update(|_, cx| {
            crate::usage::Usage::update(cx, &usage_key, |u| u.updated_at = Some(now - 3600));
        });
        workspace.update(cx, |w, cx| w.maybe_refresh_active_usage(cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "Off disables automatic refresh");

        // Clicking the ↻ button in the Usage card still refreshes immediately.
        cx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(SharedString::from("refresh-usage")).is_some(), "refresh button shown");
            window.click(SharedString::from("refresh-usage"), cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "manual refresh button always pulls");
        let usage = cx.update(|_, cx| crate::usage::Usage::get(cx, &usage_key).cloned().unwrap());
        assert!((usage.windows[0].utilization - 0.2).abs() < 1e-6);

        // Failure backoff: a failed automatic probe backs off, while manual refresh retries at once.
        workspace.update(cx, |w, cx| w.update_settings(cx, |s| s.usage_refresh_minutes = 15));
        cx.update(|_, cx| {
            crate::usage::Usage::update(cx, &usage_key, |u| u.updated_at = Some(now - 3600));
        });
        fail_next.store(true, Ordering::SeqCst);
        workspace.update(cx, |w, cx| w.maybe_refresh_active_usage(cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        workspace.update(cx, |w, cx| w.maybe_refresh_active_usage(cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 3, "recent failure backs off automatic retries");
        fail_next.store(false, Ordering::SeqCst);
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("refresh-usage"), cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 4, "manual refresh bypasses failure backoff");
    }

    #[gpui_kit::test]
    fn settings_general_changes_usage_refresh_threshold(cx: &mut TestAppContext) {
        let (window, _workspace, paths, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| cx.set_global(crate::settings::Settings::default()));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("ctrl-,");
        // General tab rows: DefaultAccount (0), EightyTwenty (1), UsageRefresh (2).
        cx.simulate_keystrokes("down down");
        // Default is 15m -> Right steps to 30m, Left back to 15m, Left to 5m, Left to Off (0).
        cx.simulate_keystrokes("right");
        assert_eq!(crate::settings::Settings::load(&paths).usage_refresh_minutes, 30);
        cx.simulate_keystrokes("left left left");
        assert_eq!(crate::settings::Settings::load(&paths).usage_refresh_minutes, 0);
        // Enter cycles forward from Off (0) to 5m.
        cx.simulate_keystrokes("enter");
        assert_eq!(crate::settings::Settings::load(&paths).usage_refresh_minutes, 5);
    }

    fn write_test_claude_login(
        home: &std::path::Path,
        config_dir: Option<&str>,
        id: &crate::accounts::AccountIdentity,
        logged_in: bool,
    ) {
        let dir = match config_dir {
            Some(d) => crate::store::expand_tilde(d, home),
            None => home.join(".claude"),
        };
        std::fs::create_dir_all(&dir).unwrap();
        let config_file = match config_dir {
            Some(_) => dir.join(".claude.json"),
            None => home.join(".claude.json"),
        };
        let plan = id.plan.as_deref().unwrap_or("pro");
        std::fs::write(
            &config_file,
            serde_json::json!({
                "oauthAccount": {
                    "emailAddress": id.email,
                    "accountUuid": id.account_uuid,
                    "organizationUuid": id.org_uuid,
                    "organizationName": id.org_name,
                    "organizationType": format!("claude_{plan}"),
                }
            })
            .to_string(),
        )
        .unwrap();
        let creds = if logged_in {
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "tok-test",
                    "expiresAt": 1999999999000_i64,
                    "accountUuid": id.account_uuid,
                    "organizationUuid": id.org_uuid,
                    "subscriptionType": plan,
                }
            })
        } else {
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "tok-old",
                    "expiresAt": 0,
                    "loginEnded": "time_limit",
                    "subscriptionType": plan,
                }
            })
        };
        std::fs::write(dir.join(".credentials.json"), creds.to_string()).unwrap();
    }

    #[gpui_kit::test]
    fn duplicate_claude_accounts_block_sending_helpers_and_usage_probes(cx: &mut TestAppContext) {
        use super::AgentKind;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let root = std::env::temp_dir().join(format!("tj-ws-dup-{}", new_id()));
        let user_home = root.join("user-home");
        let corp = crate::accounts::AccountIdentity {
            email: Some("user@corp.test".into()),
            account_uuid: Some("acc-corp".into()),
            org_uuid: Some("org-corp".into()),
            org_name: Some("Corp".into()),
            plan: Some("enterprise".into()),
        };
        let personal = crate::accounts::AccountIdentity {
            email: Some("me@personal.test".into()),
            account_uuid: Some("acc-personal".into()),
            org_uuid: Some("org-personal".into()),
            org_name: Some("Personal".into()),
            plan: Some("max".into()),
        };
        // Both ~/.claude and ~/.claude-work point to the exact same Enterprise account,
        // even with ~/.claude-work expired — reproducing the exact real-world failure mode.
        write_test_claude_login(&user_home, None, &corp, true);
        write_test_claude_login(&user_home, Some("~/.claude-work"), &corp, false);

        let (window, workspace, _paths, _) =
            open_in(cx, &root, alacritty_terminal::tty::Shell::new("/bin/sh".into(), vec![]));
        let cx = &mut VisualTestContext::from_window(window, cx);

        // Guard must block Claude immediately on launch.
        let blocked = cx.update(|_, cx| crate::accounts::blocked_reason(cx, AgentKind::Claude));
        assert!(blocked.is_some(), "duplicate login across two Claude accounts must block Claude");
        assert!(
            cx.update(|_, cx| crate::accounts::blocked_reason(cx, AgentKind::Antigravity)).is_none(),
            "other AI tools remain unblocked"
        );

        // Claude helper jobs must be refused while Antigravity helpers are still allowed.
        let claude_helper = cx.update(|_, cx| {
            crate::helper::target_if_allowed(crate::helper::Job::Overview, AgentKind::Claude, None, cx)
        });
        assert!(claude_helper.is_none(), "Claude helper jobs are blocked");
        for job in [
            crate::helper::Job::Overview,
            crate::helper::Job::Labels,
            crate::helper::Job::Changes,
            crate::helper::Job::Commit,
        ] {
            let target = cx.update(|_, cx| crate::helper::target_if_allowed(job, AgentKind::Codex, None, cx));
            assert_eq!(target, Some(crate::helper::Target::Codex { model: "default".into() }));
        }
        cx.update(|_, cx| {
            let mut settings = crate::settings::Settings::default();
            settings.set_helper(
                crate::helper::Job::Overview,
                crate::helper::Choice { agent: AgentKind::Antigravity, account: None, model: "gemini".into() },
            );
            cx.set_global(settings);
        });
        let agy_helper = cx.update(|_, cx| {
            crate::helper::target_if_allowed(crate::helper::Job::Overview, AgentKind::Claude, None, cx)
        });
        assert!(agy_helper.is_some(), "Antigravity helper jobs still run when Claude is blocked");

        // Claude usage probes must be blocked.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        workspace.update(cx, |w, _| {
            w.usage_fetcher = Some(Arc::new(move |_, _| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                Ok(crate::agent::claude::UsageSnapshot::default())
            }));
        });
        workspace.update(cx, |w, cx| w.refresh_active_usage(true, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "manual usage refresh must not probe Claude while blocked");

        // Submitting in the Claude thread must keep the user's draft and refuse to send.
        let thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        thread.update_in(cx, |t, window, cx| {
            t.set_prompt("do personal work", window, cx);
            t.submit(window, cx);
        });
        assert_eq!(
            thread.read_with(cx, |t, cx| t.prompt_text(cx)),
            "do personal work",
            "blocked submit preserves the draft"
        );
        assert!(thread.read_with(cx, |t, _| t.is_fresh()), "thread stays fresh so another AI tool can be picked");
        assert!(!thread.read_with(cx, |t, _| t.has_agent()), "no Claude session process is spawned");

        // Clicking "Open Accounts" in the workspace banner opens Settings directly on the Accounts tab.
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(SharedString::from("workspace-open-accounts"), cx);
        });
        cx.run_until_parked();
        let settings_view = workspace.read_with(cx, |w, _| w.settings_view.clone()).and_then(|v| v.upgrade()).unwrap();
        assert_eq!(settings_view.read_with(cx, |v, _| v.active_tab()), crate::settings_view::SettingsTab::Accounts);

        // Fixing ~/.claude to a distinct personal login and rechecking unblocks Claude.
        write_test_claude_login(&user_home, None, &personal, true);
        workspace.update(cx, |w, cx| w.recheck_accounts(cx));
        assert!(
            cx.update(|_, cx| crate::accounts::blocked_reason(cx, AgentKind::Claude)).is_none(),
            "distinct logins unblock Claude"
        );
        workspace.update(cx, |w, cx| w.refresh_active_usage(true, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "usage refresh resumes once unblocked");
    }

    #[gpui_kit::test]
    fn accounts_management_and_new_project_default_leave_existing_projects_unchanged(cx: &mut TestAppContext) {
        use super::{Accounts, AgentKind};
        let (window, workspace, paths, existing_dir) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| cx.set_global(crate::settings::Settings::default()));

        // Initially there is one detected Claude account ("default").
        let existing_project_account = workspace.read_with(cx, |w, _| w.state.projects[0].account.clone());
        assert_eq!(existing_project_account.as_deref(), Some("default"));

        // Add a second Claude account ("Client") and rename it via the Workspace API used by Settings -> Accounts.
        let client_id =
            workspace.update(cx, |w, cx| w.add_account("Client".into(), Some("~/.claude-client".into()), cx)).unwrap();
        assert_eq!(client_id, "client");
        workspace
            .update(cx, |w, cx| w.update_account(&client_id, "Work".into(), Some("~/.claude-work".into()), cx))
            .unwrap();
        let loaded =
            Accounts::load_or_create(&paths, workspace.read_with(cx, |w, _| w.home().to_path_buf()).as_path()).unwrap();
        assert_eq!(loaded.get(&client_id).unwrap().name, "Work");
        assert_eq!(loaded.get(&client_id).unwrap().config_dir.as_deref(), Some("~/.claude-work"));

        // Change "Default for new projects" to Claude · Work.
        workspace.update(cx, |w, cx| {
            w.set_new_project_default(
                crate::settings::ProjectDefault { agent: AgentKind::Claude, account: Some(client_id.clone()) },
                cx,
            )
        });

        // Existing project must keep its original account ("default").
        assert_eq!(
            workspace.read_with(cx, |w, _| w
                .state
                .projects
                .iter()
                .find(|p| p.path == existing_dir)
                .unwrap()
                .account
                .clone()),
            Some("default".into())
        );

        // A newly added fresh project gets the new default ("client" -> Work).
        let fresh_dir = existing_dir.parent().unwrap().join("fresh-project");
        std::fs::create_dir_all(&fresh_dir).unwrap();
        workspace.update_in(cx, |w, window, cx| w.add_project(&fresh_dir, window, cx));
        let fresh_project =
            workspace.read_with(cx, |w, _| w.state.projects.iter().find(|p| p.path == fresh_dir).unwrap().clone());
        assert_eq!(fresh_project.agent, Some(AgentKind::Claude));
        assert_eq!(fresh_project.account.as_deref(), Some("client"));

        // Removing the account that was set as new_project_default cleanly falls back to the remaining account
        // and migrates open threads off the removed account.
        let fresh_thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        assert_eq!(fresh_thread.read_with(cx, |t, _| t.account_id.clone()), "client");
        workspace.update(cx, |w, cx| w.remove_account(&client_id, cx)).unwrap();
        let fallback = workspace.read_with(cx, |w, cx| w.effective_new_project_default(cx));
        assert_eq!(fallback.account.as_deref(), Some("default"));
        assert_eq!(fresh_thread.read_with(cx, |t, _| t.account_id.clone()), "default");
    }

    #[gpui_kit::test]
    fn switching_project_from_switcher_keeps_keybindings_working(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first));

        // Open the switcher, move down past first project and its checkout to the second project, press Enter.
        cx.simulate_keystrokes("ctrl-space");
        cx.update(|window, cx| window.render_frame(cx));
        // Entries: [project 0, checkout 0, project 1]
        cx.simulate_keystrokes("down down enter");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "switched to second project");

        // Let any dialog exit animation and deferred focus timers finish.
        cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));

        let second_thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let focused = cx.update(|window, cx| second_thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "focus must stay on the new project's prompt after the switcher closes");

        // Keybindings must still work without clicking anywhere.
        cx.simulate_keystrokes("ctrl-alt-n");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first), "ctrl-alt-n works after switching");

        // Also test opening another project's checkout via Enter in the switcher: it comes back
        // to the session that project last showed.
        cx.simulate_keystrokes("ctrl-space");
        cx.update(|window, cx| window.render_frame(cx));
        // Entries: [project 0, checkout 0, project 1, checkout 1]
        cx.simulate_keystrokes("down down down enter");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "switched to second project's checkout");
        assert_eq!(workspace.read_with(cx, |w, _| w.active_thread().unwrap()), second_thread, "no new thread");

        cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));

        let focused = cx.update(|window, cx| second_thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "focus must stay on the chosen thread's prompt after the switcher closes");

        cx.simulate_keystrokes("ctrl-alt-n");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first), "ctrl-alt-n works after thread switch");
    }

    #[gpui_kit::test]
    fn the_switcher_lists_active_sessions_by_arrow_and_number_and_closes_from_the_keyboard(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        let is_open = |cx: &mut VisualTestContext| cx.update(|window, cx| window.has_active_dialog(cx));
        let settle = |cx: &mut VisualTestContext| {
            cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
            cx.run_until_parked();
            cx.update(|window, cx| window.render_frame(cx));
        };
        let active = |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        settle(cx);
        let shown = active(cx);
        let made =
            workspace.update(cx, |w, _| [w.state.new_thread(&second).unwrap(), w.state.new_thread(&second).unwrap()]);
        for id in made.iter().chain([&shown]) {
            workspace.update_in(cx, |w, window, cx| w.open_thread(id, window, cx));
            settle(cx);
        }
        let ids = workspace.update(cx, |w, cx| {
            assert!(w.active_sessions(cx).is_empty(), "an idle thread without an agent isn't in use");
            for id in &made {
                w.threads[id].update(cx, |t, _| t.status = crate::thread::Status::Running);
            }
            w.active_sessions(cx).into_iter().map(|s| s.thread_id).collect::<Vec<_>>()
        });
        assert_eq!(ids.len(), 2);

        // Its own shortcut, Ctrl+Enter and Escape close it, opening nothing.
        let before = active(cx);
        for close in ["ctrl-space", "ctrl-enter", "escape"] {
            cx.simulate_keystrokes("ctrl-space");
            settle(cx);
            assert!(is_open(cx), "it opens, to be closed with {close}");
            cx.simulate_keystrokes(close);
            settle(cx);
            assert!(!is_open(cx), "{close} closes it");
            assert_eq!(active(cx), before);
        }

        // It starts on the first session; Right goes to the next.
        cx.simulate_keystrokes("ctrl-space right enter");
        settle(cx);
        assert_eq!((is_open(cx), active(cx)), (false, ids[1].clone()));

        // Down leaves the row for the list, and Up from the list's top comes back to it.
        cx.simulate_keystrokes("ctrl-space down up enter");
        settle(cx);
        assert_eq!(active(cx), ids[0]);
        cx.simulate_keystrokes("ctrl-space down enter");
        settle(cx);
        assert_eq!(shown_project(&workspace, cx), Some(first));

        // Ctrl shows the numbers while it's held, and picks by them.
        cx.simulate_keystrokes("ctrl-space");
        let number = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.try_find(SharedString::from("switcher-number-2")).is_some()
            })
        };
        cx.simulate_modifiers_change(gpui_kit::Modifiers::default());
        assert!(!number(cx));
        cx.simulate_modifiers_change(gpui_kit::Modifiers::control());
        assert!(number(cx));
        cx.simulate_keystrokes("ctrl-2");
        settle(cx);
        assert_eq!((is_open(cx), active(cx)), (false, ids[1].clone()));
        cx.update(|window, cx| {
            let thread = workspace.read(cx).active_thread().unwrap();
            assert!(thread.read(cx).prompt_focus(cx).is_focused(window), "the session has the keyboard");
        });
    }

    #[gpui_kit::test]
    fn opening_thread_from_history_by_enter_keeps_keybindings_working(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        let first_thread_id = workspace.read_with(cx, |w, _| w.active.clone().unwrap());
        // Five previous sessions plus the current draft push the original into history.
        workspace.update(cx, |w, _| {
            w.state.thread_mut(&first_thread_id).unwrap().title = Some("Older target thread".into());
            for _ in 0..=crate::store::RECENT_THREADS {
                w.state.new_thread(&first);
            }
        });
        let latest_id = workspace.read_with(cx, |w, _| w.state.project(&first).unwrap().threads[0].id.clone());
        workspace.update_in(cx, |w, window, cx| w.open_thread(&latest_id, window, cx));
        assert_ne!(first_thread_id, latest_id);
        cx.update(|window, cx| window.render_frame(cx));

        workspace.update_in(cx, |w, window, cx| w.open_history(&first, window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("Older target");
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(workspace.read_with(cx, |w, _| w.active.clone()), Some(first_thread_id));

        cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));

        let active_thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let focused = cx.update(|window, cx| active_thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "focus must stay on the chosen thread's prompt after history closes");

        cx.simulate_keystrokes("ctrl-alt-n");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "ctrl-alt-n works after history switch");
    }

    #[gpui_kit::test]
    fn clicking_project_in_switcher_keeps_keybindings_working(cx: &mut TestAppContext) {
        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (first, second) = two_projects(&workspace, cx);
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first));

        cx.simulate_keystrokes("ctrl-space");
        cx.update(|window, cx| window.render_frame(cx));
        cx.update(|window, cx| {
            window.click(SharedString::from(format!("switcher-{second}")), cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&second), "switched to second project");

        cx.background_executor.advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));

        let second_thread = workspace.read_with(cx, |w, _| w.active_thread().unwrap());
        let focused = cx.update(|window, cx| second_thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(focused, "focus must stay on the new project's prompt after clicking in switcher");

        cx.simulate_keystrokes("ctrl-alt-n");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(shown_project(&workspace, cx).as_ref(), Some(&first), "ctrl-alt-n works after click-switching");
    }

    #[gpui_kit::test]
    fn an_updated_cli_has_its_model_list_read_again(cx: &mut TestAppContext) {
        use super::{AgentKind, ModelList};
        let (_, workspace, _, _) = open_quiet(cx);
        let choice = |value: &str| crate::agent::ModelChoice {
            value: value.into(),
            name: value.into(),
            description: String::new(),
            resolved: None,
            efforts: Vec::new(),
        };
        workspace.update(cx, |w, cx| {
            let account = ModelList::Claude("default".into());
            // Nothing was read yet, so nothing is out of date.
            for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
                w.mark_models_stale(agent);
            }
            assert!(w.models_stale.is_empty());

            assert!(w.start_loading(&account, false));
            w.models.insert("default".into(), vec![choice("opus")]);
            w.finish_loading(&account, true, true, cx);
            assert!(!w.start_loading(&account, true), "read once while the CLI stays the same");

            w.mark_models_stale(AgentKind::Claude);
            assert!(w.start_loading(&account, true));
            assert!(w.models.contains_key("default"), "the old list shows until the new one is in");
            // Updated once more while the list is being read: that answer may be the old CLI's.
            w.mark_models_stale(AgentKind::Claude);
            assert!(!w.start_loading(&account, true));
            w.finish_loading(&account, true, true, cx);
            assert!(w.start_loading(&account, true));
            // A failed read is tried again at the next check.
            w.finish_loading(&account, false, true, cx);
            assert!(w.models_stale.contains(&account));

            w.agy_models = Some(Vec::new());
            w.codex_models_requested = true;
            w.mark_models_stale(AgentKind::Codex);
            w.mark_models_stale(AgentKind::Antigravity);
            assert!(w.models_stale.contains(&ModelList::Codex) && w.models_stale.contains(&ModelList::Antigravity));

            w.keep_agy_models(vec![choice("gemini-5-new-low"), choice("gemini-5-new-high")], cx);
            let threads = &w.state.agent_models[&AgentKind::Antigravity];
            assert_eq!(threads.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(), ["default", "gemini-5-new"]);
            assert_eq!(threads[1].efforts, ["low", "high"]);
        });
    }

    #[gpui_kit::test]
    fn accounts_flags_missing_codex_adapter_and_recheck_detects_install_live(cx: &mut TestAppContext) {
        use super::AgentKind;
        use std::sync::atomic::{AtomicBool, Ordering};
        static ACP_READY: AtomicBool = AtomicBool::new(false);
        fn fake_tools() -> super::InstalledTools {
            super::InstalledTools { codex_acp: ACP_READY.load(Ordering::SeqCst), codex_cli: true, agy: false }
        }
        ACP_READY.store(false, Ordering::SeqCst);

        let (window, workspace, _, _) = open_quiet(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let user_home = workspace.read_with(cx, |w, _| w.home().to_path_buf());
        std::fs::create_dir_all(user_home.join(".codex")).unwrap();
        std::fs::write(
            user_home.join(".codex/models_cache.json"),
            serde_json::json!({
                "models": [
                    {"slug": "gpt-cli-top", "display_name": "GPT CLI Top", "visibility": "list", "priority": 1},
                    {"slug": "gpt-cli-hidden", "display_name": "Hidden", "visibility": "hide", "priority": 0}
                ]
            })
            .to_string(),
        )
        .unwrap();

        workspace.update_in(cx, |w, window, cx| {
            w.detect_tools = fake_tools;
            w.refresh_tools(cx);
            w.load_codex_cli_models(cx);
            w.open_settings_tab(crate::settings_view::SettingsTab::Accounts, window, cx);
        });
        cx.update(|window, cx| window.render_frame(cx));

        // Before codex-acp is installed: Accounts shows the missing-adapter row, threads don't offer Codex,
        // and Settings -> Models still offers Codex from models_cache.json.
        assert!(
            cx.debug_bounds("settings-tool-codex-missing-adapter").is_some(),
            "Accounts tab must show missing-adapter warning when codex CLI is installed without codex-acp"
        );
        workspace.read_with(cx, |w, cx| {
            assert!(!w.available_agents().contains(&AgentKind::Codex));
            assert!(!w.active_thread().unwrap().read(cx).menus.agents.contains(&AgentKind::Codex));
            let codex_models: Vec<_> = w
                .helper_options()
                .into_iter()
                .filter(|o| o.choice.agent == AgentKind::Codex)
                .map(|o| o.choice.model)
                .collect();
            assert_eq!(codex_models, ["gpt-cli-top"]);
        });

        // Simulate installing codex-acp and clicking Recheck (no TJ restart).
        ACP_READY.store(true, Ordering::SeqCst);
        cx.update(|window, cx| {
            window.click(SharedString::from("accounts-recheck"), cx);
            window.render_frame(cx);
        });
        assert!(
            cx.debug_bounds("settings-tool-codex-missing-adapter").is_none(),
            "missing-adapter row disappears once codex-acp is detected by Recheck"
        );
        workspace.read_with(cx, |w, cx| {
            assert!(w.available_agents().contains(&AgentKind::Codex));
            assert!(
                w.active_thread().unwrap().read(cx).menus.agents.contains(&AgentKind::Codex),
                "open threads immediately get Codex in their agent menu after Recheck"
            );
        });
    }
}

mod mobile;
mod mobile_notes;
mod search;

/// Whether a phone's notebook operation only reads, so it needs no epoch or command ID.
pub(crate) fn mobile_notebook_read(op: &str) -> bool {
    mobile_notes::NOTEBOOK_READS.contains(&op)
}

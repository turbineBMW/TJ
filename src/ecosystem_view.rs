//! An ecosystem's page ([`crate::ecosystem`]), shown in a tab of any of its projects: what looks
//! like one piece of work and could be a change set, the change sets with their steps in order,
//! each repository's branch and open pull requests, and what was merged lately across all of them.
//!
//! One cursor moves through all of it with the arrow keys; Enter acts on what it's on.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Escape, Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    text::TextView,
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};

use crate::ecosystem::{
    self, ChangeSet, Ecosystem, EcosystemStore, Repo, Step, Suggestion, repo_name, short_reference,
};
use crate::github::RecentPr;
use crate::notes_view::{ago, ago_long};
use crate::prs_view::{Colors, PrsView, checks_dot, status_look};
use crate::tracked::{PrStatus, TrackedPr};
use crate::working::ActivityDot;
use crate::workspace::Workspace;

pub const CONTEXT: &str = "Ecosystem";
/// Showing the page reads the repositories again when they were last read longer ago than this.
const STALE: Duration = Duration::from_secs(60);
/// While the page is on screen in a focused window, they are read again this often.
const POLL: Duration = Duration::from_secs(3 * 60);
const POLL_POWER_SAVER: Duration = Duration::from_secs(10 * 60);
/// How many open pull requests are listed under a repository.
const OPEN_SHOWN: usize = 6;
/// What "merged lately" is, and how many of those are listed.
const LATELY: u64 = 14 * 24 * 60 * 60;
const MERGED_SHOWN: usize = 12;

gpui_kit::actions!(
    ecosystem,
    [
        NextRow,
        PreviousRow,
        Activate,
        MoveUp,
        MoveDown,
        RemoveRow,
        NewChangeSet,
        AddStep,
        RenameChangeSet,
        ShowDiff,
        Summarize,
        Finish,
        ShowFinished,
        EditEcosystem,
        RefreshEcosystem
    ]
);

/// The page's own keys; they apply while it has focus and a text box doesn't take them.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some(CONTEXT);
    vec![
        KeyBinding::new("down", NextRow, cx),
        KeyBinding::new("up", PreviousRow, cx),
        KeyBinding::new("enter", Activate, cx),
        KeyBinding::new("alt-up", MoveUp, cx),
        KeyBinding::new("alt-down", MoveDown, cx),
        KeyBinding::new("delete", RemoveRow, cx),
        KeyBinding::new("alt-n", NewChangeSet, cx),
        KeyBinding::new("alt-a", AddStep, cx),
        KeyBinding::new("alt-t", RenameChangeSet, cx),
        KeyBinding::new("alt-d", ShowDiff, cx),
        KeyBinding::new("alt-s", Summarize, cx),
        KeyBinding::new("alt-f", Finish, cx),
        KeyBinding::new("alt-h", ShowFinished, cx),
        KeyBinding::new("alt-e", EditEcosystem, cx),
        KeyBinding::new("alt-r", RefreshEcosystem, cx),
        KeyBinding::new("f5", RefreshEcosystem, cx),
    ]
}

pub enum EcosystemEvent {
    OpenProject(String),
    /// Show a pull request in its project's GitHub tab.
    OpenPr {
        project: String,
        number: u64,
    },
    /// Show several repositories' changes in one review.
    Diff {
        change: String,
        title: String,
        patch: String,
    },
    /// Change its name and projects.
    Edit,
    DeleteChangeSet(String),
}

impl EventEmitter<EcosystemEvent> for EcosystemView {}

/// What the cursor can be on.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    /// By [`Suggestion::key`].
    Suggestion(String),
    Change(String),
    Step(String, usize),
    Repo(String),
}

impl Row {
    fn change(&self) -> Option<&str> {
        match self {
            Row::Change(id) | Row::Step(id, _) => Some(id),
            _ => None,
        }
    }
}

/// The one text box, and what it's for.
struct Editor {
    change: String,
    /// The change set's title, rather than a new step.
    title: bool,
    input: Entity<InputState>,
    _subscription: Subscription,
}

pub struct EcosystemView {
    store: Entity<EcosystemStore>,
    workspace: WeakEntity<Workspace>,
    id: String,
    repos: Vec<Repo>,
    suggestions: Vec<Suggestion>,
    loading: bool,
    loaded: Option<Instant>,
    /// The projects and pull requests the last read was for, whether or not it could read them.
    asked: HashSet<String>,
    /// Never read git or GitHub, or ask a model (tests).
    offline: bool,
    visible: bool,
    cursor: Option<Row>,
    editor: Option<Editor>,
    show_finished: bool,
    summarizing: HashSet<String>,
    diffing: HashSet<String>,
    /// What the header says after an action, and whether it went well.
    flash: Option<(bool, String)>,
    scroll: ScrollHandle,
    /// Where the cursor is, to bring it into view.
    anchor: ScrollAnchor,
    focus: FocusHandle,
    _poll: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EcosystemView {
    pub fn new(
        store: Entity<EcosystemStore>,
        workspace: WeakEntity<Workspace>,
        id: String,
        offline: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![cx.observe(&store, |this: &mut Self, _, cx| {
            this.suggest(cx);
            if this.loaded.is_some() && this.has_unread(cx) {
                this.load(cx);
            }
            cx.notify();
        })];
        let poll = cx.spawn(async move |this, cx| {
            loop {
                let saver = cx.update(|cx| crate::power_profile::power_saver(cx));
                cx.background_executor().timer(if saver { POLL_POWER_SAVER } else { POLL }).await;
                let again = this.update(cx, |this: &mut Self, cx| {
                    if this.visible {
                        this.load(cx);
                    }
                });
                if again.is_err() {
                    break;
                }
            }
        });
        let scroll = ScrollHandle::new();
        Self {
            store,
            workspace,
            id,
            repos: Vec::new(),
            suggestions: Vec::new(),
            loading: false,
            loaded: None,
            asked: HashSet::new(),
            offline,
            visible: false,
            cursor: None,
            editor: None,
            show_finished: false,
            summarizing: HashSet::new(),
            diffing: HashSet::new(),
            flash: None,
            anchor: ScrollAnchor::for_handle(scroll.clone()),
            scroll,
            focus: cx.focus_handle(),
            _poll: poll,
            _subscriptions: subscriptions,
        }
    }

    pub fn title(&self, cx: &App) -> String {
        self.eco(cx).map(|e| e.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| "Ecosystem".into())
    }

    fn eco<'a>(&self, cx: &'a App) -> Option<&'a Ecosystem> {
        self.store.read(cx).get(&self.id)
    }

    /// The page came to the front: focus it, and read the repositories again if it's been a while.
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.editor {
            Some(editor) => editor.input.update(cx, |i, cx| i.focus(window, cx)),
            None => window.focus(&self.focus, cx),
        }
        self.load_stale(cx);
    }

    /// Whether the page is on screen in a focused window.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if visible && !self.visible {
            self.load_stale(cx);
        }
        self.visible = visible;
    }

    // ---------- reading the repositories ----------

    fn load_stale(&mut self, cx: &mut Context<Self>) {
        if self.loaded.is_none_or(|at| at.elapsed() > STALE) {
            self.load(cx);
        }
    }

    /// What a read should cover: the projects, and the pull requests nothing is known about yet.
    fn wanted(eco: &Ecosystem) -> HashSet<String> {
        let unknown = eco.changes.iter().flat_map(ChangeSet::prs).filter(|p| p.title.is_empty());
        eco.members.iter().map(|m| m.project.clone()).chain(unknown.map(|p| p.url.clone())).collect()
    }

    /// A project was added, or a pull request by its link, since the last read. One that read
    /// couldn't get (its folder isn't here, say) doesn't count: asking again wouldn't help.
    fn has_unread(&self, cx: &App) -> bool {
        self.eco(cx).is_some_and(|eco| !Self::wanted(eco).is_subset(&self.asked))
    }

    /// Read every repository, and the pull requests in change sets, in the background.
    fn load(&mut self, cx: &mut Context<Self>) {
        if self.loading || self.offline {
            return;
        }
        self.loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            // Started in here, as the workspace may be what's showing the page right now.
            let Ok(Some((sources, eco))) = this.update(cx, |this: &mut Self, cx| {
                let eco = this.eco(cx).cloned();
                let sources = eco.as_ref().map(|eco| this.sources(eco, cx));
                this.loading = sources.is_some();
                this.asked = eco.as_ref().map(Self::wanted).unwrap_or_default();
                sources.zip(eco)
            }) else {
                return;
            };
            let (repos, fresh, failed) = cx
                .background_executor()
                .spawn(async move {
                    let repos = ecosystem::load_repos(sources);
                    let (mut fresh, missing) = ecosystem::fresh_from(&eco, &repos);
                    let mut failed = HashMap::new();
                    for (url, result) in crate::tracked::fetch_all(missing) {
                        match result {
                            Ok(Some(pr)) => drop(fresh.insert(url, pr)),
                            Ok(None) => {}
                            Err(err) => drop(failed.insert(url, format!("{err:#}"))),
                        }
                    }
                    (repos, fresh, failed)
                })
                .await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.loading = false;
                this.loaded = Some(Instant::now());
                this.take_in(repos);
                let id = this.id.clone();
                this.store.update(cx, |s, cx| {
                    s.edit(
                        &id,
                        |eco| {
                            eco.apply(&fresh);
                            for step in eco.changes.iter_mut().flat_map(|c| c.steps.iter_mut()) {
                                if let Step::Pr { pr } = step
                                    && let Some(error) = failed.get(&pr.url)
                                {
                                    pr.error = Some(error.clone());
                                }
                            }
                        },
                        cx,
                    )
                });
                this.suggest(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// A repository that couldn't be read keeps the pull requests it had.
    fn take_in(&mut self, mut repos: Vec<Repo>) {
        for repo in repos.iter_mut().filter(|r| r.error.is_some()) {
            if let Some(old) = self.repos.iter_mut().find(|r| r.project == repo.project) {
                repo.open = std::mem::take(&mut old.open);
                repo.merged = std::mem::take(&mut old.merged);
                repo.slug = repo.slug.take().or(old.slug.take());
            }
        }
        self.repos = repos;
    }

    #[cfg(test)]
    pub fn pretend_repos(&mut self, repos: Vec<Repo>, cx: &mut Context<Self>) {
        self.take_in(repos);
        self.loaded = Some(Instant::now());
        self.asked = self.eco(cx).map(Self::wanted).unwrap_or_default();
        self.suggest(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub fn would_read_again(&self, cx: &App) -> bool {
        self.has_unread(cx)
    }

    fn sources(&self, eco: &Ecosystem, cx: &App) -> Vec<ecosystem::Source> {
        let Some(workspace) = self.workspace.upgrade() else { return Vec::new() };
        let workspace = workspace.read(cx);
        eco.members
            .iter()
            .filter_map(|m| {
                let project = workspace.project_by_id(&m.project)?;
                let known = self.repos.iter().find(|r| r.project == m.project).and_then(|r| r.login.clone());
                Some(ecosystem::Source {
                    project: project.id.clone(),
                    path: project.path.clone(),
                    login: project.github_account.clone().or(known),
                })
            })
            .collect()
    }

    fn suggest(&mut self, cx: &App) {
        self.suggestions =
            self.eco(cx).map(|eco| ecosystem::suggest(eco, &self.repos, crate::store::now())).unwrap_or_default();
    }

    // ---------- the cursor ----------

    /// Everything the cursor stops at, from top to bottom.
    fn rows(&self, cx: &App) -> Vec<Row> {
        let Some(eco) = self.eco(cx) else { return Vec::new() };
        let mut rows: Vec<Row> = self.suggestions.iter().map(|s| Row::Suggestion(s.key())).collect();
        for change in self.shown_changes(eco) {
            rows.push(Row::Change(change.id.clone()));
            rows.extend((0..change.steps.len()).map(|ix| Row::Step(change.id.clone(), ix)));
        }
        rows.extend(eco.members.iter().map(|m| Row::Repo(m.project.clone())));
        rows
    }

    /// The change sets listed: those going, newest first, then the finished ones if asked for.
    fn shown_changes<'a>(&self, eco: &'a Ecosystem) -> Vec<&'a ChangeSet> {
        let mut going: Vec<&ChangeSet> = eco.changes.iter().filter(|c| c.finished.is_none()).rev().collect();
        if self.show_finished {
            let mut finished: Vec<&ChangeSet> = eco.changes.iter().filter(|c| c.finished.is_some()).collect();
            finished.sort_by_key(|c| std::cmp::Reverse(c.finished));
            going.extend(finished);
        }
        going
    }

    fn step_cursor(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.flash = None;
        let rows = self.rows(cx);
        if rows.is_empty() {
            return;
        }
        let at = self.cursor.as_ref().and_then(|c| rows.iter().position(|r| r == c));
        let next = at.map_or(0, |at| (at as isize + step).clamp(0, rows.len() as isize - 1) as usize);
        self.cursor = Some(rows[next].clone());
        self.anchor.scroll_to(window, cx);
        cx.notify();
    }

    /// The change set the cursor is in, else the only one going.
    fn current_change(&self, cx: &App) -> Option<String> {
        if let Some(id) = self.cursor.as_ref().and_then(Row::change) {
            return Some(id.to_string());
        }
        let mut going = self.eco(cx)?.changes.iter().filter(|c| c.finished.is_none());
        going.next().filter(|_| going.next().is_none()).map(|c| c.id.clone())
    }

    /// Run `act` on the change set the keys are for, or say how to pick one.
    fn with_change(&mut self, cx: &mut Context<Self>, act: impl FnOnce(&mut Self, String, &mut Context<Self>)) {
        match self.current_change(cx) {
            Some(id) => act(self, id, cx),
            None => self.say(false, "Pick a change set first, with ↑ and ↓", cx),
        }
    }

    fn say(&mut self, ok: bool, text: impl Into<String>, cx: &mut Context<Self>) {
        self.flash = Some((ok, text.into()));
        cx.notify();
    }

    fn activate(&mut self, cx: &mut Context<Self>) {
        match self.cursor.clone() {
            Some(Row::Suggestion(key)) => self.accept(&key, cx),
            Some(Row::Change(id)) => self.show_diff(id, cx),
            Some(Row::Step(id, ix)) => self.activate_step(&id, ix, cx),
            Some(Row::Repo(project)) => cx.emit(EcosystemEvent::OpenProject(project)),
            None => {}
        }
    }

    // ---------- changing it ----------

    fn edit<R>(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Ecosystem) -> R) -> Option<R> {
        let id = self.id.clone();
        self.store.update(cx, |s, cx| s.edit(&id, change, cx))
    }

    fn edit_change<R>(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ChangeSet) -> R,
    ) -> Option<R> {
        self.edit(cx, |eco| eco.change_mut(id).map(change)).flatten()
    }

    /// Make a suggestion a change set, or add its pull requests to the one they belong with.
    fn accept(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(suggestion) = self.suggestions.iter().find(|s| s.key() == key).cloned() else { return };
        let title = suggestion.prs.first().map(TrackedPr::display_title).unwrap_or_default();
        let steps: Vec<Step> = suggestion.prs.into_iter().map(|pr| Step::Pr { pr: Box::new(pr) }).collect();
        let id = match suggestion.change {
            Some(id) => {
                self.edit_change(&id, cx, |change| {
                    for step in steps {
                        change.add(step);
                    }
                });
                id
            }
            None => {
                let change = ChangeSet::new(&title, steps);
                let id = change.id.clone();
                self.edit(cx, |eco| eco.changes.push(change));
                id
            }
        };
        self.cursor = Some(Row::Change(id));
        self.suggest(cx);
        cx.notify();
    }

    fn dismiss(&mut self, key: &str, cx: &mut Context<Self>) {
        self.edit(cx, |eco| {
            if !eco.dismissed.iter().any(|k| k == key) {
                eco.dismissed.push(key.to_string());
            }
        });
        self.cursor = None;
        self.suggest(cx);
        cx.notify();
    }

    fn new_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let change = ChangeSet::new("New change set", Vec::new());
        let id = change.id.clone();
        if self.edit(cx, |eco| eco.changes.push(change)).is_some() {
            self.cursor = Some(Row::Change(id.clone()));
            self.open_editor(id, true, window, cx);
        }
    }

    /// Tick a step off (or back on); a pull request is shown.
    fn activate_step(&mut self, id: &str, ix: usize, cx: &mut Context<Self>) {
        let pr = self.eco(cx).and_then(|e| e.change(id)?.steps.get(ix)?.pr().cloned());
        if let Some(pr) = pr {
            return self.open_pr(&pr, cx);
        }
        self.edit_change(id, cx, |change| {
            if let Some(Step::Task { done, .. }) = change.steps.get_mut(ix) {
                *done = !*done;
            }
        });
    }

    /// In its project's GitHub tab, or the browser when it's on none of the projects' repositories.
    fn open_pr(&mut self, pr: &TrackedPr, cx: &mut Context<Self>) {
        let repo = self.repos.iter().find(|r| r.slug.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&pr.repo)));
        match (repo, pr.number) {
            (Some(repo), Some(number)) => cx.emit(EcosystemEvent::OpenPr { project: repo.project.clone(), number }),
            _ => cx.open_url(&pr.url),
        }
    }

    fn move_step(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(Row::Step(id, ix)) = self.cursor.clone() else { return };
        let moved = self.edit_change(&id, cx, |change| {
            let to = ix.checked_add_signed(by).filter(|to| *to < change.steps.len() && ix < change.steps.len())?;
            change.steps.swap(ix, to);
            Some(to)
        });
        if let Some(to) = moved.flatten() {
            self.cursor = Some(Row::Step(id, to));
        }
        cx.notify();
    }

    fn remove_row(&mut self, cx: &mut Context<Self>) {
        match self.cursor.clone() {
            Some(Row::Suggestion(key)) => self.dismiss(&key, cx),
            Some(Row::Change(id)) => cx.emit(EcosystemEvent::DeleteChangeSet(id)),
            Some(Row::Step(id, ix)) => self.remove_step(&id, ix, cx),
            _ => {}
        }
    }

    fn remove_step(&mut self, id: &str, ix: usize, cx: &mut Context<Self>) {
        let left = self.edit_change(id, cx, |change| {
            if ix < change.steps.len() {
                change.steps.remove(ix);
            }
            change.steps.len()
        });
        self.cursor = Some(match left {
            Some(left) if left > 0 => Row::Step(id.to_string(), ix.min(left - 1)),
            _ => Row::Change(id.to_string()),
        });
        cx.notify();
    }

    fn finish(&mut self, id: String, cx: &mut Context<Self>) {
        let finished = self.edit_change(&id, cx, |change| {
            change.finished = match change.finished {
                Some(_) => None,
                None => Some(crate::store::now()),
            };
            change.finished.is_some()
        });
        if finished == Some(true) && !self.show_finished {
            self.cursor = None;
            self.say(true, "Finished. Alt+H shows the finished ones.", cx);
        }
        cx.notify();
    }

    fn add_pr(&mut self, id: &str, pr: TrackedPr, cx: &mut Context<Self>) {
        if self.edit_change(id, cx, |change| change.add(Step::Pr { pr: Box::new(pr) })) == Some(false) {
            self.say(true, "Already in this change set", cx);
        }
    }

    fn open_editor(&mut self, change: String, title: bool, window: &mut Window, cx: &mut Context<Self>) {
        let value = match title {
            true => self.eco(cx).and_then(|e| Some(e.change(&change)?.title.clone())).unwrap_or_default(),
            false => String::new(),
        };
        let placeholder = match title {
            true => "What the work is",
            false => "A step to tick off (Deploy the web app), a PR's link, or its repository and number (ios #3)",
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder));
        let subscription = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_editor(window, cx);
            }
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        self.flash = None;
        self.editor = Some(Editor { change, title, input, _subscription: subscription });
        cx.notify();
    }

    fn save_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else { return };
        let text = editor.input.read(cx).value().trim().to_string();
        let mut added = false;
        if editor.title {
            if !text.is_empty() {
                self.edit_change(&editor.change, cx, |change| change.title = text);
            }
        } else if let Some(pr) = self.find_pr(&text) {
            self.add_pr(&editor.change, pr, cx);
            added = true;
        } else if let Some(step) = Step::parse(&text) {
            self.edit_change(&editor.change, cx, |change| change.add(step));
            added = true;
        }
        if added {
            // Steps are usually written down several at a time; an empty one ends it.
            self.open_editor(editor.change, false, window, cx);
        } else {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    /// The pull request `text` names: `FieldHook-iOS #3`, `ios#3`. The end of a repository's name
    /// is enough when only one matches.
    fn find_pr(&self, text: &str) -> Option<TrackedPr> {
        let (name, number) = text.rsplit_once('#')?;
        let (name, number) = (name.trim().to_lowercase(), number.trim().parse::<u64>().ok()?);
        if name.is_empty() || name.contains(char::is_whitespace) {
            return None;
        }
        let slugs = || self.repos.iter().filter_map(|r| Some((r, r.slug.as_deref()?.to_lowercase())));
        let exact = slugs().find(|(_, slug)| *slug == name || repo_name(slug) == name);
        let (repo, _) = exact.or_else(|| {
            let mut ends = slugs().filter(|(_, slug)| slug.ends_with(&name));
            ends.next().filter(|_| ends.next().is_none())
        })?;
        let known = repo.open.iter().chain(&repo.merged).find(|p| p.pr.number == number);
        known.and_then(|p| ecosystem::track(&p.pr)).or_else(|| {
            let url = format!("https://github.com/{}/pull/{number}", repo.slug.as_deref()?);
            TrackedPr::new(&url, crate::notes::Author::User)
        })
    }

    // ---------- its diff and summary ----------

    fn show_diff(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(change) = self.eco(cx).and_then(|e| e.change(&id)).cloned() else { return };
        let prs: Vec<TrackedPr> = change.prs().filter(|p| p.status != PrStatus::Closed).cloned().collect();
        if prs.is_empty() {
            return self.say(false, "It has no pull requests to compare yet. Alt+A adds one.", cx);
        }
        if self.offline || !self.diffing.insert(id.clone()) {
            return;
        }
        self.flash = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (patch, problems) =
                cx.background_executor().spawn(async move { ecosystem::combined_patch(&prs) }).await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.diffing.remove(&id);
                if !problems.is_empty() {
                    this.flash = Some((false, format!("Couldn't read {}", problems.join("; "))));
                }
                if !patch.trim().is_empty() {
                    cx.emit(EcosystemEvent::Diff { change: id, title: change.title, patch });
                } else if this.flash.is_none() {
                    this.flash = Some((true, "Its pull requests change no files".into()));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn summarize(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(eco) = self.eco(cx) else { return };
        let Some(change) = eco.change(&id).cloned() else { return };
        if change.prs().next().is_none() {
            return self.say(false, "It has no pull requests to sum up yet. Alt+A adds one.", cx);
        }
        let roles: HashMap<String, String> = eco
            .members
            .iter()
            .filter_map(|m| {
                let repo = self.repos.iter().find(|r| r.project == m.project)?;
                Some((repo.slug.clone()?, m.role.clone()))
            })
            .collect();
        let target = self.workspace.upgrade().and_then(|w| w.read(cx).change_summary_target(cx));
        let Some(target) = target else {
            return self.say(false, "No model is available for change summaries. Pick one in Settings, Models.", cx);
        };
        if !self.summarizing.insert(id.clone()) {
            return;
        }
        self.flash = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let stamp = change.stamp();
            let cwd = crate::store::home_dir();
            let result = cx
                .background_executor()
                .spawn(async move { ecosystem::summarize(&target, &cwd, &change, &roles) })
                .await;
            let _ = this.update(cx, |this: &mut Self, cx| {
                this.summarizing.remove(&id);
                match result {
                    Ok(summary) => {
                        this.edit_change(&id, cx, |change| {
                            change.summary = summary;
                            change.summary_of = stamp;
                        });
                    }
                    Err(err) => this.flash = Some((false, format!("No summary: {err:#}"))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- rendering ----------

    fn project_name(&self, id: &str, cx: &App) -> Option<String> {
        let workspace = self.workspace.upgrade()?;
        workspace.read(cx).project_by_id(id).map(|p| p.name.clone())
    }

    /// A row the cursor can be on: tinted when it is, and picked by a click.
    fn row(&self, row: Row, c: &Colors, cx: &mut Context<Self>) -> Stateful<Div> {
        let on = self.cursor.as_ref() == Some(&row);
        let id = match &row {
            Row::Suggestion(key) => format!("eco-suggestion-{key}"),
            Row::Change(id) => format!("eco-change-{id}"),
            Row::Step(id, ix) => format!("eco-step-{id}-{ix}"),
            Row::Repo(id) => format!("eco-repo-{id}"),
        };
        div()
            .id(SharedString::from(id))
            .px_3()
            .py_1p5()
            .rounded_md()
            .border_1()
            .border_color(if on { c.accent.opacity(0.7) } else { transparent_black() })
            .when(on, |el| el.bg(c.accent.opacity(0.08)).anchor_scroll(Some(self.anchor.clone())))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    if this.editor.is_none() {
                        window.focus(&this.focus, cx);
                    }
                    this.cursor = Some(row.clone());
                    cx.notify();
                }),
            )
    }

    fn section(&self, title: &str, hint: String, c: &Colors) -> Div {
        h_flex()
            .gap_2()
            .px_1()
            .text_xs()
            .text_color(c.muted)
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title.to_uppercase()))
            .child(div().min_w_0().truncate().child(hint))
    }

    /// A pull request in a line: its state, repository and number, title, checks and review.
    fn pr_line(&self, pr: &TrackedPr, c: &Colors) -> Div {
        let (icon, color) = status_look(pr.status, c);
        let done = !pr.status.is_active();
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .text_sm()
            .child(Icon::new(icon).small().text_color(color))
            .child(div().flex_none().text_color(c.muted).child(short_reference(pr)))
            .child(div().min_w_0().truncate().when(done, |el| el.text_color(c.muted)).child(pr.title.clone()))
            .when(pr.status.is_active(), |el| el.children(checks_dot(pr.checks, c)))
            .when_some(pr.error.clone(), |el, error| {
                el.child(div().flex_none().text_xs().text_color(c.yellow).child(format!("Couldn't read it: {error}")))
            })
    }

    fn render_header(&self, eco: &Ecosystem, c: &Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let open: usize = self.repos.iter().map(|r| r.open.len()).sum();
        let going = eco.changes.iter().filter(|c| c.finished.is_none()).count();
        let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        let mut summary = vec![plural(eco.members.len(), "project")];
        if self.loaded.is_some() {
            summary.push(plural(open, "open PR"));
        }
        summary.push(plural(going, "change set"));
        h_flex()
            .flex_none()
            .px_4()
            .py_2p5()
            .gap_3()
            .border_b_1()
            .border_color(c.border)
            .child(Icon::new(IconName::Workflow).text_color(c.accent))
            .child(
                v_flex()
                    .flex_none()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(self.title(cx)))
                    .child(div().text_xs().text_color(c.muted).child(summary.join(" · "))),
            )
            .child(div().flex_1())
            .when_some(self.store.read(cx).error.clone(), |el, error| {
                el.child(div().min_w_0().text_xs().text_color(c.red).line_clamp(2).child(error))
            })
            .when_some(self.flash.clone(), |el, (ok, text)| {
                let color = if ok { c.green } else { c.red };
                el.child(div().min_w_0().text_xs().text_color(color).line_clamp(2).child(text))
            })
            .when(self.loading, |el| el.child(ActivityDot::new().small()))
            .child(
                Button::new("eco-refresh")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .tooltip("Read the repositories again  (Alt+R)")
                    .disabled(self.loading)
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .child(
                Button::new("eco-edit")
                    .small()
                    .ghost()
                    .icon(IconName::Pencil)
                    .label("Edit")
                    .tooltip("Its name, projects and their parts  (Alt+E)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(EcosystemEvent::Edit))),
            )
            .child(
                Button::new("eco-new")
                    .small()
                    .primary()
                    .icon(IconName::Plus)
                    .label("New change set")
                    .tooltip("Alt+N")
                    .on_click(cx.listener(|this, _, window, cx| this.new_change(window, cx))),
            )
    }

    fn render_suggestion(
        &self,
        ix: usize,
        suggestion: &Suggestion,
        eco: &Ecosystem,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let joins = suggestion.change.as_deref().and_then(|id| eco.change(id)).map(|c| c.title.clone());
        let what = match &joins {
            Some(title) => format!("Looks like part of “{title}”: {}", suggestion.why),
            None => format!("Looks like one piece of work: {}", suggestion.why),
        };
        let (accept, dismiss) = (suggestion.key(), suggestion.key());
        self.row(Row::Suggestion(suggestion.key()), c, cx)
            .bg(c.accent.opacity(0.06))
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(IconName::Info).small().text_color(c.accent))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(what))
                    .child(
                        Button::new(("eco-accept", ix))
                            .xsmall()
                            .primary()
                            .label(if joins.is_some() { "Add" } else { "Make a change set" })
                            .tooltip("Enter")
                            .on_click(cx.listener(move |this, _, _, cx| this.accept(&accept, cx))),
                    )
                    .child(
                        Button::new(("eco-dismiss", ix))
                            .xsmall()
                            .ghost()
                            .label("Dismiss")
                            .tooltip("Delete")
                            .on_click(cx.listener(move |this, _, _, cx| this.dismiss(&dismiss, cx))),
                    ),
            )
            .children(suggestion.prs.iter().map(|pr| h_flex().pl_6().pt_1().child(self.pr_line(pr, c))))
            .into_any_element()
    }

    /// A click that does `act` to a change set.
    fn on_change(
        id: &str,
        act: fn(&mut Self, String, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + use<> {
        let (id, view) = (id.to_string(), cx.entity());
        move |_, _, cx| view.update(cx, |this, cx| act(this, id.clone(), cx))
    }

    fn render_change(&self, change: &ChangeSet, c: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let id = change.id.clone();
        let editor = self.editor.as_ref().filter(|e| e.change == id);
        let finished = change.finished.is_some();
        let (diffing, summarizing) = (self.diffing.contains(&id), self.summarizing.contains(&id));
        let current = change.next();
        let status = match change.finished {
            Some(at) => format!("{} · finished {}", change.status(), ago_long(at)),
            None => change.status(),
        };
        let button = |name: &str, icon: IconName, tip: &'static str| {
            Button::new(SharedString::from(format!("eco-{name}-{id}"))).xsmall().ghost().icon(icon).tooltip(tip)
        };
        let title: AnyElement = match editor.filter(|e| e.title) {
            Some(editor) => self.text_box(&editor.input).into_any_element(),
            None => div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .when(finished, |el| el.text_color(c.muted))
                .child(change.title.clone())
                .into_any_element(),
        };
        let header = self
            .row(Row::Change(id.clone()), c, cx)
            .child(
                h_flex()
                    .gap_1()
                    .child(title)
                    .when(diffing || summarizing, |el| el.child(ActivityDot::new().small()))
                    .child(
                        button("diff", IconName::FileDiff, "Every repository's changes in one review  (Alt+D)")
                            .label("Changes")
                            .disabled(diffing)
                            .on_click(Self::on_change(&id, Self::show_diff, cx)),
                    )
                    .child(
                        button("summary", IconName::MessageSquareText, "Sum up what it changes, with a model  (Alt+S)")
                            .label("Sum up")
                            .disabled(summarizing)
                            .on_click(Self::on_change(&id, Self::summarize, cx)),
                    )
                    .child(self.add_menu(change, cx))
                    .child(
                        button("finish", IconName::Check, "Put it away as finished, or bring it back  (Alt+F)")
                            .label(if finished { "Reopen" } else { "Finish" })
                            .when(change.complete() && !finished, |b| b.primary())
                            .on_click(Self::on_change(&id, Self::finish, cx)),
                    ),
            )
            .child(div().text_xs().text_color(c.muted).child(status))
            .when_some(change.next_text().filter(|_| !finished), |el, next| {
                el.child(
                    h_flex()
                        .gap_1p5()
                        .text_xs()
                        .child(Icon::new(IconName::ArrowRight).xsmall().text_color(c.accent))
                        .child(div().min_w_0().truncate().child(format!("Next: {next}"))),
                )
            })
            .when(change.complete() && !finished, |el| {
                el.child(div().text_xs().text_color(c.green).child("Everything is done"))
            });
        let steps: Vec<AnyElement> = change
            .steps
            .iter()
            .enumerate()
            .map(|(ix, step)| self.render_step(change, ix, step, current == Some(ix), c, cx))
            .collect();
        let stale = !change.summary.is_empty() && change.summary_of != change.stamp();
        v_flex()
            .p_1()
            .gap_0p5()
            .rounded_lg()
            .bg(c.card.opacity(0.5))
            .child(header)
            .children(steps)
            .when_some(editor.filter(|e| !e.title), |el, editor| {
                el.child(h_flex().px_3().py_1().child(self.text_box(&editor.input)))
            })
            .when(!change.summary.is_empty(), |el| {
                let text_id = SharedString::from(format!("eco-summary-text-{id}"));
                el.child(
                    v_flex()
                        .mx_3()
                        .my_1p5()
                        .p_3()
                        .gap_1()
                        .rounded_md()
                        .bg(c.bg)
                        .text_sm()
                        .child(TextView::markdown(text_id, change.summary.clone()).selectable(true))
                        .when(stale, |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(c.yellow)
                                    .child("Written before the pull requests changed. Alt+S writes it again."),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn text_box(&self, input: &Entity<InputState>) -> Div {
        div().relative().flex_1().child(Input::new(input).small()).child(crate::caret::overlay(input))
    }

    fn render_step(
        &self,
        change: &ChangeSet,
        ix: usize,
        step: &Step,
        next: bool,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (open, remove) = (change.id.clone(), change.id.clone());
        let key = format!("{}-{ix}", change.id);
        let body = match step {
            Step::Pr { pr } => self.pr_line(pr, c),
            Step::Task { text, done } => h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .text_sm()
                .child(
                    Icon::new(if *done { IconName::CircleCheck } else { IconName::CircleDashed })
                        .small()
                        .text_color(if *done { c.green } else { c.muted }),
                )
                .child(div().min_w_0().truncate().when(*done, |el| el.text_color(c.muted)).child(text.clone())),
        };
        self.row(Row::Step(change.id.clone(), ix), c, cx)
            .py_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(16.))
                            .flex_none()
                            .text_xs()
                            .text_color(if next { c.accent } else { c.muted })
                            .when(next, |el| el.font_weight(FontWeight::BOLD))
                            .child((ix + 1).to_string()),
                    )
                    .child(
                        body.id(SharedString::from(format!("eco-step-body-{key}")))
                            .test_support()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.activate_step(&open, ix, cx))),
                    )
                    .child(
                        Button::new(SharedString::from(format!("eco-step-remove-{key}")))
                            .xsmall()
                            .ghost()
                            .icon(IconName::X)
                            .tooltip("Take it out  (Delete). Alt+↑ and Alt+↓ move it.")
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_step(&remove, ix, cx))),
                    ),
            )
            .into_any_element()
    }

    /// Add a step in words, or one of the pull requests just read.
    fn add_menu(&self, change: &ChangeSet, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let id = change.id.clone();
        let inside: HashSet<&str> = change.prs().map(|p| p.url.as_str()).collect();
        let choices: Vec<TrackedPr> = self
            .repos
            .iter()
            .flat_map(|r| r.open.iter().chain(r.merged.iter().take(3)))
            .filter_map(|p| ecosystem::track(&p.pr))
            .filter(|p| !inside.contains(p.url.as_str()))
            .collect();
        Button::new(SharedString::from(format!("eco-add-{id}")))
            .xsmall()
            .ghost()
            .icon(IconName::Plus)
            .label("Add")
            .tooltip("A step, or a pull request by its link or number  (Alt+A)")
            .dropdown_menu(move |menu, _, _| {
                let (view, change) = (this.clone(), id.clone());
                let mut menu =
                    menu.scrollable(true).max_h(px(420.)).item(PopupMenuItem::new("Step, link or number…").on_click(
                        move |_, window, cx| view.update(cx, |v, cx| v.open_editor(change.clone(), false, window, cx)),
                    ));
                if !choices.is_empty() {
                    menu = menu.separator();
                }
                for pr in &choices {
                    let (view, change, pr) = (this.clone(), id.clone(), pr.clone());
                    let mut label = format!("{}  {}", short_reference(&pr), pr.title);
                    if label.chars().count() > 70 {
                        label = label.chars().take(69).chain(['…']).collect();
                    }
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .on_click(move |_, _, cx| view.update(cx, |v, cx| v.add_pr(&change, pr.clone(), cx))),
                    );
                }
                menu
            })
    }

    fn render_repo(&self, member: &ecosystem::Member, c: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let row = self.row(Row::Repo(member.project.clone()), c, cx);
        let Some(name) = self.project_name(&member.project, cx) else {
            return row
                .text_sm()
                .text_color(c.muted)
                .child("A project whose folder isn't on this machine, or that was removed from TJ")
                .into_any_element();
        };
        let repo = self.repos.iter().find(|r| r.project == member.project);
        let local = repo.and_then(|r| r.local.as_ref());
        let small = |text: String, color: Hsla| div().flex_none().text_xs().text_color(color).child(text);
        let project = member.project.clone();
        let mut line = h_flex()
            .gap_3()
            .child(
                div()
                    .id(SharedString::from(format!("eco-open-{}", member.project)))
                    .test_support()
                    .flex_none()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|el| el.underline())
                    .child(name)
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(EcosystemEvent::OpenProject(project.clone())))),
            )
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(c.muted).child(member.role.clone()));
        if let Some(local) = local {
            if local.dirty > 0 {
                line = line.child(small(format!("{} uncommitted", local.dirty), c.yellow));
            }
            if local.ahead > 0 {
                line = line.child(small(format!("↑{} to push", local.ahead), c.yellow));
            }
            if local.behind > 0 {
                line = line.child(small(format!("↓{} to pull", local.behind), c.muted));
            }
            let branch = local.branch.clone().unwrap_or_else(|| "detached".into());
            line = line.child(
                h_flex()
                    .max_w(px(280.))
                    .gap_1()
                    .text_xs()
                    .text_color(c.muted)
                    .child(Icon::new(IconName::GitBranch).xsmall())
                    .child(div().min_w_0().truncate().child(branch)),
            );
        }
        if let Some(repo) = repo.filter(|r| !r.worktrees.is_empty()) {
            let branches = repo.worktrees.join(", ");
            let count = repo.worktrees.len();
            line = line.child(
                small(format!("+{count} worktree{}", if count == 1 { "" } else { "s" }), c.muted)
                    .id(SharedString::from(format!("eco-trees-{}", member.project)))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(branches.clone()).build(window, cx)
                    }),
            );
        }
        let open = repo.map(|r| r.open.as_slice()).unwrap_or_default();
        let (bots, people): (Vec<&RecentPr>, Vec<&RecentPr>) =
            open.iter().partition(|p| ecosystem::by_a_bot(&p.pr.head));
        let more = people.len().saturating_sub(OPEN_SHOWN);
        let mut rest = Vec::new();
        if more > 0 {
            rest.push(format!("{more} more open"));
        }
        if !bots.is_empty() {
            rest.push(format!("{} open from dependency bots", bots.len()));
        }
        let lines: Vec<AnyElement> =
            people.into_iter().take(OPEN_SHOWN).filter_map(|p| self.render_pr_link("open", p, true, c, cx)).collect();
        row.child(line)
            .children(lines)
            .when(!rest.is_empty(), |el| {
                el.child(div().pl_4().pt_0p5().text_xs().text_color(c.muted).child(rest.join(" · ")))
            })
            .when_some(repo.and_then(|r| r.error.clone()), |el, error| {
                el.child(
                    div().pl_4().pt_0p5().text_xs().text_color(c.yellow).child(format!("Couldn't read it: {error}")),
                )
            })
            .when(repo.is_some_and(|r| r.slug.is_none() && r.error.is_none()), |el| {
                el.child(div().pl_4().pt_0p5().text_xs().text_color(c.muted).child("Not on GitHub"))
            })
            .into_any_element()
    }

    /// A pull request of one of the repositories, opened by a click.
    fn render_pr_link(
        &self,
        list: &str,
        recent: &RecentPr,
        indent: bool,
        c: &Colors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pr = ecosystem::track(&recent.pr)?;
        let line = self
            .pr_line(&pr, c)
            .id(SharedString::from(format!("eco-{list}-{}", pr.url)))
            .cursor_pointer()
            .when(indent, |el| el.pl_4().pt_1())
            .when(!indent, |el| el.px_3().py_0p5())
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(c.muted)
                    .child(ago(recent.merged_at.or(pr.changed).unwrap_or(pr.added))),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.open_pr(&pr, cx)));
        Some(line.into_any_element())
    }

    fn render_body(&self, eco: &Ecosystem, c: &Colors, cx: &mut Context<Self>) -> impl IntoElement {
        let suggestions: Vec<AnyElement> = self
            .suggestions
            .iter()
            .enumerate()
            .map(|(ix, s)| self.render_suggestion(ix, s, eco, c, cx).into_any_element())
            .collect();
        let shown = self.shown_changes(eco);
        let none = shown.is_empty();
        let changes: Vec<AnyElement> = shown.into_iter().map(|change| self.render_change(change, c, cx)).collect();
        let finished = eco.changes.iter().filter(|c| c.finished.is_some()).count();
        let repos: Vec<AnyElement> = eco.members.iter().map(|m| self.render_repo(m, c, cx)).collect();
        let now = crate::store::now();
        let mut merged: Vec<&RecentPr> = self
            .repos
            .iter()
            .flat_map(|r| &r.merged)
            .filter(|p| p.merged_at.is_some_and(|at| now.saturating_sub(at) < LATELY))
            .filter(|p| !ecosystem::by_a_bot(&p.pr.head))
            .collect();
        merged.sort_by_key(|p| std::cmp::Reverse(p.merged_at));
        let merged: Vec<AnyElement> = merged
            .into_iter()
            .take(MERGED_SHOWN)
            .filter_map(|p| self.render_pr_link("merged", p, false, c, cx))
            .collect();
        let keys = "↑↓ pick · Enter open or tick · Alt+A add · Alt+T rename · Alt+↑↓ reorder · Delete remove";
        v_flex()
            .id("eco-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p_4()
            .gap_5()
            .when(!suggestions.is_empty(), |el| {
                el.child(
                    v_flex()
                        .gap_1p5()
                        .child(self.section("Suggested", "Enter accepts, Delete dismisses".into(), c))
                        .children(suggestions),
                )
            })
            .child(
                v_flex()
                    .gap_1p5()
                    .child(self.section("Change sets", if none { String::new() } else { keys.into() }, c).when(
                        finished > 0,
                        |el| {
                            el.child(div().flex_1()).child(
                                Button::new("eco-finished")
                                    .xsmall()
                                    .ghost()
                                    .label(if self.show_finished {
                                        "Hide finished · Alt+H".to_string()
                                    } else {
                                        format!("{finished} finished · Alt+H")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_finished(cx))),
                            )
                        },
                    ))
                    .when(none, |el| {
                        el.child(div().px_1().text_sm().text_color(c.muted).child(
                            "None going. A change set keeps the pull requests of one piece of work together, with \
                             the steps between them in order. Alt+N starts one.",
                        ))
                    })
                    .children(changes),
            )
            .child(v_flex().gap_1().child(self.section("Projects", "Enter opens one".into(), c)).children(repos))
            .when(!merged.is_empty(), |el| {
                el.child(
                    v_flex()
                        .gap_0p5()
                        .child(self.section("Merged lately", "The last two weeks, across every project".into(), c))
                        .children(merged),
                )
            })
    }

    fn toggle_finished(&mut self, cx: &mut Context<Self>) {
        self.show_finished = !self.show_finished;
        cx.notify();
    }
}

impl Focusable for EcosystemView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for EcosystemView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = PrsView::colors(cx);
        let page = div()
            .id("ecosystem")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(c.bg)
            .text_color(c.fg);
        let Some(eco) = self.eco(cx).cloned() else {
            return page
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(c.muted)
                .child("This ecosystem was deleted. Its projects are still here; close this tab with Ctrl+W.");
        };
        // A text box's own keys come first; these are for the rows.
        let typing = |this: &Self| this.editor.is_some();
        page.capture_action(cx.listener(|this, _: &Escape, window, cx| {
            if this.editor.is_some() {
                this.close_editor(window, cx);
                cx.stop_propagation();
            }
        }))
        .on_action(cx.listener(|this, _: &NextRow, window, cx| this.step_cursor(1, window, cx)))
        .on_action(cx.listener(|this, _: &PreviousRow, window, cx| this.step_cursor(-1, window, cx)))
        .on_action(cx.listener(move |this, _: &Activate, _, cx| {
            if !typing(this) {
                this.activate(cx)
            }
        }))
        .on_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_step(-1, cx)))
        .on_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_step(1, cx)))
        .on_action(cx.listener(move |this, _: &RemoveRow, _, cx| {
            if !typing(this) {
                this.remove_row(cx)
            }
        }))
        .on_action(cx.listener(|this, _: &NewChangeSet, window, cx| this.new_change(window, cx)))
        .on_action(cx.listener(|this, _: &AddStep, window, cx| {
            this.with_change(cx, |this, id, cx| this.open_editor(id, false, window, cx))
        }))
        .on_action(cx.listener(|this, _: &RenameChangeSet, window, cx| {
            this.with_change(cx, |this, id, cx| this.open_editor(id, true, window, cx))
        }))
        .on_action(cx.listener(|this, _: &ShowDiff, _, cx| this.with_change(cx, Self::show_diff)))
        .on_action(cx.listener(|this, _: &Summarize, _, cx| this.with_change(cx, Self::summarize)))
        .on_action(cx.listener(|this, _: &Finish, _, cx| this.with_change(cx, Self::finish)))
        .on_action(cx.listener(|this, _: &ShowFinished, _, cx| this.toggle_finished(cx)))
        .on_action(cx.listener(|_, _: &EditEcosystem, _, cx| cx.emit(EcosystemEvent::Edit)))
        .on_action(cx.listener(|this, _: &RefreshEcosystem, _, cx| this.load(cx)))
        .child(self.render_header(&eco, &c, cx))
        .child(self.render_body(&eco, &c, cx))
    }
}
